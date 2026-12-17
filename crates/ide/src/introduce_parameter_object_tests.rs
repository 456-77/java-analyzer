//! Introduce Parameter Object 的测试。

use test_fixture::fixture;

use crate::{
    IntroduceParameterObjectKind as Kind, IntroduceParameterObjectRequest as Request,
    RefactorSeverity,
};

/// 改过的文件（路径 → 全文）和新建的文件（路径 → 内容）。
struct Applied {
    files: Vec<(String, String)>,
    created: Vec<(String, String)>,
}

impl Applied {
    fn file(&self, path: &str) -> &str {
        self.files
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("{path} was not changed: {:?}", self.files))
    }

    fn created(&self, name: &str) -> &str {
        self.created
            .iter()
            .find(|(file, _)| file == name)
            .map(|(_, text)| text.as_str())
            .unwrap_or_else(|| panic!("{name} was not created: {:?}", self.created))
    }
}

fn apply(fx: &test_fixture::Fixture, change: &crate::SourceChange) -> Applied {
    let mut files = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx
            .files
            .iter()
            .find(|file| file.file_id == *file_id)
            .expect("edit outside the fixture");
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        files.push((file.path.clone(), text));
    }
    files.sort();
    let created = change
        .file_creates
        .iter()
        .map(|(_, name, text)| (name.clone(), text.clone()))
        .collect();
    Applied { files, created }
}

fn position(fx: &test_fixture::Fixture) -> crate::FilePosition {
    let (_, file_id, offset) = fx.position();
    crate::FilePosition { file_id, offset }
}

fn request(params: &[&str], class_name: &str, kind: Kind) -> Request {
    Request {
        parameters: params.iter().map(|p| (*p).to_owned()).collect(),
        class_name: class_name.to_owned(),
        package: None,
        kind,
        parameter_name: None,
    }
}

fn introduce(fixture_text: &str, request: &Request) -> Applied {
    let fx = fixture(fixture_text);
    let change =
        crate::change_signature::introduce_parameter_object_edit(&fx.db, position(&fx), request)
            .unwrap_or_else(|problems| panic!("unexpected problems: {problems:?}"));
    apply(&fx, &change)
}

fn problems(fixture_text: &str, request: &Request) -> Vec<String> {
    let fx = fixture(fixture_text);
    match crate::change_signature::introduce_parameter_object_edit(&fx.db, position(&fx), request) {
        Ok(change) => panic!("expected problems, got {change:?}"),
        Err(problems) => problems
            .into_iter()
            .inspect(|p| assert_eq!(p.severity, RefactorSeverity::Error))
            .map(|p| p.message)
            .collect(),
    }
}

#[test]
fn packs_arguments_and_rewrites_reads_into_a_record() {
    let out = introduce(
        r#"
//- /p/Shop.java
package p;

public class Shop {
    /**
     * Charges a customer.
     *
     * @param customer who pays
     * @param amount how much
     * @param currency in which currency
     */
    public String char$0ge(String customer, int amount, String currency) {
        Runnable log = () -> System.out.println(currency);
        return customer + amount + currency;
    }

    String again() {
        return charge("b", 5, "USD");
    }
}
//- /p/Main.java
package p;

class Main {
    String run(Shop shop) {
        return shop.charge("a", 1 + 2, "EUR");
    }
}
"#,
        &request(&["amount", "currency"], "ChargeParameter", Kind::Record),
    );
    assert_eq!(
        out.created("ChargeParameter.java"),
        "package p;\n\npublic record ChargeParameter(int amount, String currency) {\n}\n"
    );
    let shop = out.file("/p/Shop.java");
    assert!(
        shop.contains("public String charge(String customer, ChargeParameter chargeParameter) {"),
        "{shop}"
    );
    assert!(
        shop.contains("System.out.println(chargeParameter.currency());"),
        "{shop}"
    );
    assert!(
        shop.contains("return customer + chargeParameter.amount() + chargeParameter.currency();"),
        "{shop}"
    );
    assert!(
        shop.contains("return charge(\"b\", new ChargeParameter(5, \"USD\"));"),
        "{shop}"
    );
    assert!(shop.contains("     * @param customer who pays\n     * @param chargeParameter\n"));
    assert!(!shop.contains("how much"));
    assert!(out
        .file("/p/Main.java")
        .contains("shop.charge(\"a\", new ChargeParameter(1 + 2, \"EUR\"));"));
}

#[test]
fn creates_a_class_with_getters() {
    let out = introduce(
        r#"
//- /p/Window.java
package p;

import java.util.List;
import java.util.Map;

public class Window {
    void res$0ize(int width, int height, boolean visible, List<String> tags) {
        if (visible) {
            System.out.println(width * height + tags.size());
        }
    }

    void run() {
        resize(1, 2, true, List.of());
    }
}
"#,
        &Request {
            parameter_name: Some("size".to_owned()),
            ..request(&["width", "height", "visible", "tags"], "Size", Kind::Class)
        },
    );
    assert_eq!(
        out.created("Size.java"),
        r#"package p;

import java.util.List;

public class Size {
    private final int width;
    private final int height;
    private final boolean visible;
    private final List<String> tags;

    public Size(int width, int height, boolean visible, List<String> tags) {
        this.width = width;
        this.height = height;
        this.visible = visible;
        this.tags = tags;
    }

    public int getWidth() {
        return width;
    }

    public int getHeight() {
        return height;
    }

    public boolean isVisible() {
        return visible;
    }

    public List<String> getTags() {
        return tags;
    }
}
"#
    );
    let window = out.file("/p/Window.java");
    assert!(window.contains("void resize(Size size) {"), "{window}");
    assert!(window.contains("if (size.isVisible()) {"), "{window}");
    assert!(
        window.contains("size.getWidth() * size.getHeight() + size.getTags().size()"),
        "{window}"
    );
    assert!(
        window.contains("resize(new Size(1, 2, true, List.of()));"),
        "{window}"
    );
}

#[test]
fn keeps_the_other_parameters_in_place_and_their_modifiers() {
    let out = introduce(
        r#"
//- /p/Plot.java
package p;

public class Plot {
    static void dr$0aw(int x, final String label, int y) {
        System.out.println(label + x + y);
    }

    static void run() {
        draw(1, "a", 2);
    }
}
"#,
        &request(&["x", "y"], "Point", Kind::Record),
    );
    let plot = out.file("/p/Plot.java");
    assert!(
        plot.contains("static void draw(Point point, final String label) {"),
        "{plot}"
    );
    assert!(plot.contains("System.out.println(label + point.x() + point.y());"));
    assert!(plot.contains("draw(new Point(1, 2), \"a\");"), "{plot}");
}

#[test]
fn single_parameter_keeps_its_name_out_of_the_body() {
    let out = introduce(
        r#"
//- /p/Greeter.java
package p;

public class Greeter {
    String gr$0eet(final String name) {
        return "hi " + name;
    }
}
"#,
        &Request {
            parameter_name: Some("who".to_owned()),
            ..request(&["name"], "Person", Kind::Record)
        },
    );
    let greeter = out.file("/p/Greeter.java");
    assert!(greeter.contains("String greet(Person who) {"), "{greeter}");
    assert!(
        greeter.contains("return \"hi \" + who.name();"),
        "{greeter}"
    );
}

#[test]
fn constructors_calls_and_this_forwarding_are_rewritten() {
    let out = introduce(
        r#"
//- /p/Account.java
package p;

public class Account {
    private final String owner;
    private final long cents;

    public Ac$0count(String owner, long cents) {
        this.owner = owner;
        this.cents = cents;
    }

    Account(String owner) {
        this(owner, 0L);
    }

    static Account open() {
        return new Account("x", 10L);
    }
}
//- /p/Savings.java
package p;

class Savings extends Account {
    Savings() {
        super("s", 5L);
    }
}
"#,
        &request(&["owner", "cents"], "AccountData", Kind::Record),
    );
    let account = out.file("/p/Account.java");
    assert!(
        account.contains("public Account(AccountData accountData) {"),
        "{account}"
    );
    assert!(
        account.contains("this.owner = accountData.owner();"),
        "{account}"
    );
    assert!(
        account.contains("this.cents = accountData.cents();"),
        "{account}"
    );
    assert!(
        account.contains("this(new AccountData(owner, 0L));"),
        "{account}"
    );
    assert!(
        account.contains("return new Account(new AccountData(\"x\", 10L));"),
        "{account}"
    );
    assert!(out
        .file("/p/Savings.java")
        .contains("super(new AccountData(\"s\", 5L));"));
}

#[test]
fn call_sites_in_other_packages_get_an_import() {
    let out = introduce(
        r#"
//- /p/Shop.java
package p;

public class Shop {
    public void ad$0d(String sku, int count) {}
}
//- /q/Client.java
package q;

import p.Shop;

class Client {
    void run(Shop shop) {
        shop.add("a", 1);
    }
}
"#,
        &request(&["sku", "count"], "Line", Kind::Record),
    );
    let client = out.file("/q/Client.java");
    assert!(client.contains("import p.Line;"), "{client}");
    assert!(client.contains("shop.add(new Line(\"a\", 1));"), "{client}");
}

#[test]
fn non_contiguous_selection_moves_arguments_to_the_first_position() {
    let out = introduce(
        r#"
//- /p/Box.java
package p;

public class Box {
    int vo$0lume(int a, String unit, int b) {
        return a * b + unit.length();
    }

    int run() {
        return volume(1, "cm", 2);
    }
}
"#,
        &request(&["a", "b"], "Sides", Kind::Record),
    );
    let text = out.file("/p/Box.java");
    assert!(
        text.contains("int volume(Sides sides, String unit) {"),
        "{text}"
    );
    assert!(
        text.contains("return volume(new Sides(1, 2), \"cm\");"),
        "{text}"
    );
}

#[test]
fn reordering_side_effect_arguments_is_refused() {
    let messages = problems(
        r#"
//- /p/Box.java
package p;

public class Box {
    int vo$0lume(int a, int k, int b) {
        return a + k + b;
    }

    int next() { return 1; }

    int run() {
        return volume(next(), next(), next());
    }
}
"#,
        &request(&["a", "b"], "Sides", Kind::Record),
    );
    assert!(messages[0].contains("副作用"), "{messages:?}");
}

#[test]
fn refuses_what_it_cannot_rewrite() {
    let check = |body: &str, params: &[&str], needle: &str| {
        let messages = problems(body, &request(params, "Args", Kind::Record));
        assert!(
            messages.iter().any(|m| m.contains(needle)),
            "{needle}: {messages:?}"
        );
    };
    check(
        "class A { void m$0(int a, int b) { a = b; } }",
        &["a", "b"],
        "被赋值",
    );
    check(
        "class A { void m$0(int a, int b) { a++; } }",
        &["a"],
        "被赋值",
    );
    check(
        "class A { void m$0(int a, int b) { a += 1; } }",
        &["a"],
        "被赋值",
    );
    check(
        "class A { void m$0(int a, int... rest) {} }",
        &["rest"],
        "可变参数",
    );
    check(
        "abstract class A { abstract void m$0(int a); }",
        &["a"],
        "没有方法体",
    );
    check("interface A { void m$0(int a); }", &["a"], "没有方法体");
    check(
        "class A { <T> void m$0(T a, int b) {} }",
        &["a"],
        "类型变量",
    );
    check("class A { void m$0(int a) {} }", &["nope"], "方法没有形参");
    check("class A { void m$0(int a) {} }", &[], "至少选择一个形参");
    check(
        "class A { void m$0(int a) {} void k() { Runnable r = this::m; } }",
        &["a"],
        "方法引用",
    );
    check(
        "record R(int a) { R$0(int a) { this.a = a; } }",
        &["a"],
        "记录的构造器",
    );
    check(
        "class A { void m$0(int a, int b) { int args = 1; } }",
        &["a"],
        "局部变量重名",
    );
    check(
        "class A { int args; void m$0(int a) { System.out.println(args); } }",
        &["a"],
        "遮住",
    );
}

#[test]
fn refuses_overriding_and_overridden_methods() {
    let messages = problems(
        r#"
class A { void m$0(int a) {} }
class B extends A { void m(int a) {} }
"#,
        &request(&["a"], "Args", Kind::Record),
    );
    assert!(messages[0].contains("覆写"), "{messages:?}");
}

#[test]
fn validates_the_class_and_the_package() {
    let source = "package p;\nclass A { void m$0(int a) {} }\nclass Taken {}";
    let messages = problems(source, &request(&["a"], "Taken", Kind::Record));
    assert!(messages[0].contains("已经存在"), "{messages:?}");
    let messages = problems(source, &request(&["a"], "not valid", Kind::Record));
    assert!(messages[0].contains("不是合法的类名"), "{messages:?}");
    let messages = problems(
        source,
        &Request {
            package: Some("other".to_owned()),
            ..request(&["a"], "Args", Kind::Record)
        },
    );
    assert!(messages[0].contains("所在的包"), "{messages:?}");
    let messages = problems(
        source,
        &Request {
            parameter_name: Some("1x".to_owned()),
            ..request(&["a"], "Args", Kind::Record)
        },
    );
    assert!(messages[0].contains("不是合法的形参名"), "{messages:?}");
}

#[test]
fn info_lists_the_parameters_and_suggests_names() {
    let fx = fixture(
        r#"
package p;

class Shop {
    void creat$0eOrder(String customer, int qty, String... notes) {}
}
"#,
    );
    let info =
        crate::change_signature::introduce_parameter_object_info(&fx.db, position(&fx)).unwrap();
    assert!(!info.is_constructor);
    assert_eq!(info.method_name, "createOrder");
    assert_eq!(info.suggested_class_name, "CreateOrderParameter");
    assert_eq!(info.suggested_parameter_name, "createOrderParameter");
    assert_eq!(info.package, "p");
    let params: Vec<(&str, &str)> = info
        .parameters
        .iter()
        .map(|p| (p.name.as_str(), p.ty.as_str()))
        .collect();
    assert_eq!(
        params,
        [
            ("customer", "String"),
            ("qty", "int"),
            ("notes", "String...")
        ]
    );
    assert!(info.problems.is_empty(), "{:?}", info.problems);

    let fx = fixture("class A { void m$0() {} }");
    assert!(
        crate::change_signature::introduce_parameter_object_info(&fx.db, position(&fx)).is_none()
    );

    let fx = fixture("abstract class A { abstract void m$0(int a); }");
    let info =
        crate::change_signature::introduce_parameter_object_info(&fx.db, position(&fx)).unwrap();
    assert_eq!(info.problems.len(), 1);
}
