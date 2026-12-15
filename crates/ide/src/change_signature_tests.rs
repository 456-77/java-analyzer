//! 按新签名更新用法的测试。

use syntax::TextRange;
use test_fixture::fixture;

/// 带光标的文件里，把 `edits` 的每一项（新文本 → 旧文本）换回去得到编辑之前的文本，
/// 再在光标处执行"按新签名更新用法"。返回修改后的 `路径 → 全文`。
fn change_signature(
    fixture_text: &str,
    edits: &[(&str, &str)],
) -> Option<Result<Vec<(String, String)>, String>> {
    let fx = fixture(fixture_text);
    let (source, file_id, offset) = fx.position();
    let after: &str = source.text(&fx.db);
    let mut before = after.to_owned();
    for (new, old) in edits {
        assert!(before.contains(new), "{new:?}");
        before = before.replacen(new, old, 1);
    }
    let tracker = crate::SignatureTracker::from_edit(&before, after);
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let update = crate::change_signature::change_signature(&fx.db, range, &tracker)?;
    Some(update.change.map(|change| apply_change(&fx, &change)))
}

fn apply_change(fx: &test_fixture::Fixture, change: &crate::SourceChange) -> Vec<(String, String)> {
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

fn dialog_edit(
    fx: &test_fixture::Fixture,
    request: &mut crate::ChangeSignatureRequest,
) -> Result<Vec<(String, String)>, String> {
    let (file_id, offset) = fx
        .cursor
        .as_ref()
        .map(|(file, offset)| (file.file_id, *offset))
        .unwrap();
    let change = crate::change_signature::change_signature_edit(
        &fx.db,
        crate::FilePosition { file_id, offset },
        request,
    )?;
    Ok(apply_change(fx, &change))
}

fn file_text<'a>(files: &'a [(String, String)], path: &str) -> &'a str {
    files
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, t)| t.as_str())
        .unwrap_or_else(|| panic!("{path} 没有被修改: {files:?}"))
}

#[test]
fn updates_calls_overrides_and_docs() {
    let files = change_signature(
        r#"
//- /a/Shape.java
package a;
public abstract class Shape {
    /**
     * Scales the shape.
     *
     * @param factor the factor
     * @param label the label
     */
    public abstract void sc$0ale(String label, double factor, boolean round);
}
//- /a/Circle.java
package a;
public class Circle extends Shape {
    /**
     * @param f the factor
     * @param label the label
     */
    @Override
    public void scale(double f, String label) {
        System.out.println(label + f);
    }
}
//- /b/Main.java
package b;
import a.*;
class Main {
    double compute() { return 1.0; }
    void run(Shape s) {
        s.scale(2.0, "x");
        new Circle().scale(compute(), "y");
        boolean round = true;
        s.scale(1.0, "z");
    }
}
"#,
        &[(
            "String label, double factor, boolean round",
            "double factor, String label",
        )],
    )
    .expect("应当提供")
    .expect("应当可以完成");
    let shape = file_text(&files, "/a/Shape.java");
    assert!(
        shape.contains(
            "     * @param label the label\n     * @param factor the factor\n     * @param round\n     */"
        ),
        "{shape}"
    );
    let circle = file_text(&files, "/a/Circle.java");
    assert!(
        circle.contains("public void scale(String label, double f, boolean round) {"),
        "{circle}"
    );
    assert!(
        circle.contains(
            "     * @param label the label\n     * @param f the factor\n     * @param round\n"
        ),
        "{circle}"
    );
    let main = file_text(&files, "/b/Main.java");
    assert!(main.contains("s.scale(\"x\", 2.0, false);"), "{main}");
    assert!(
        main.contains("new Circle().scale(\"y\", compute(), false);"),
        "{main}"
    );
    assert!(main.contains("s.scale(\"z\", 1.0, round);"), "{main}");
}

#[test]
fn refuses_to_drop_side_effects() {
    let result = change_signature(
        r#"
class Main {
    int next() { return 1; }
    void f$0(int a) {}
    void g() { f(1, next()); }
}
"#,
        &[("void f(int a)", "void f(int a, int b)")],
    )
    .expect("应当提供");
    let err = result.expect_err("删除有副作用的实参应当被拒绝");
    assert!(err.contains("next()"), "{err}");
}

#[test]
fn renames_method_parameters_and_method_refs() {
    let files = change_signature(
        r#"
interface Fn { int apply(int v); }
class Main {
    int doub$0led(int value) { return x * 2; }
    int run() {
        Fn f = this::twice;
        return twice(3) + f.apply(1);
    }
}
"#,
        &[("int doubled(int value)", "int twice(int x)")],
    )
    .unwrap()
    .unwrap();
    let main = &files[0].1;
    assert!(
        main.contains("int doubled(int value) { return value * 2; }"),
        "{main}"
    );
    assert!(main.contains("Fn f = this::doubled;"), "{main}");
    assert!(main.contains("return doubled(3) + f.apply(1);"), "{main}");
}

#[test]
fn refuses_method_refs_that_no_longer_fit() {
    let result = change_signature(
        r#"
interface Fn { int apply(int v); }
class Main {
    int tw$0ice(int x, int y) { return x * 2; }
    int run() {
        Fn f = this::twice;
        return f.apply(1);
    }
}
"#,
        &[("int twice(int x, int y)", "int twice(int x)")],
    )
    .unwrap();
    assert!(result.expect_err("方法引用对不上").contains("lambda"));
}

#[test]
fn constructor_calls() {
    let files = change_signature(
        r#"
//- /Point.java
class Point {
    Po$0int(int x, int y, int z) {}
    Point() { this(0, 0); }
}
//- /Point3.java
class Point3 extends Point {
    Point3(int a) { super(a, a); }
}
//- /Main.java
class Main {
    Point p = new Point(1, 2);
}
"#,
        &[("Point(int x, int y, int z)", "Point(int x, int y)")],
    )
    .unwrap()
    .unwrap();
    let point = file_text(&files, "/Point.java");
    assert!(point.contains("Point() { this(0, 0, 0); }"), "{point}");
    let sub = file_text(&files, "/Point3.java");
    assert!(sub.contains("super(a, a, 0);"), "{sub}");
    let main = file_text(&files, "/Main.java");
    assert!(main.contains("new Point(1, 2, 0);"), "{main}");
}

#[test]
fn enum_constructor_arguments() {
    let files = change_signature(
        r#"
enum Color {
    RED(1), GREEN(2) { },
    BLUE;
    Col$0or(int rgb, boolean dark) {}
    Color() { this(0); }
}
"#,
        &[("Color(int rgb, boolean dark)", "Color(int rgb)")],
    )
    .unwrap()
    .unwrap();
    let text = &files[0].1;
    assert!(
        text.contains("RED(1, false), GREEN(2, false) { },"),
        "{text}"
    );
    assert!(text.contains("BLUE;"), "{text}");
    assert!(text.contains("Color() { this(0, false); }"), "{text}");
}

#[test]
fn anonymous_and_diamond_implementations() {
    let files = change_signature(
        r#"
//- /Fn.java
interface Fn<T> {
    void app$0ly(T t, int times);
}
//- /Main.java
class Main {
    void run() {
        Fn<String> a = new Fn<>() {
            @Override
            public void apply(String t) {}
        };
        Fn<String> b = new Fn<String>() {
            @Override
            public void apply(String s) {}
        };
        a.apply("x");
        b.apply("y");
    }
}
"#,
        &[("void apply(T t, int times)", "void apply(T t)")],
    )
    .unwrap()
    .unwrap();
    let main = file_text(&files, "/Main.java");
    assert!(
        main.contains("public void apply(String t, int times) {}"),
        "{main}"
    );
    assert!(
        main.contains("public void apply(String s, int times) {}"),
        "{main}"
    );
    assert!(main.contains("a.apply(\"x\", 0);"), "{main}");
    assert!(main.contains("b.apply(\"y\", 0);"), "{main}");
}

#[test]
fn varargs_stay_last() {
    let files = change_signature(
        r#"
class Log {
    void lo$0g(int level, String fmt, Object... args) {}
    void run() {
        log("a %s %s", 1, 2);
        log("none");
    }
}
"#,
        &[(
            "void log(int level, String fmt, Object... args)",
            "void log(String fmt, Object... args)",
        )],
    )
    .unwrap()
    .unwrap();
    let text = &files[0].1;
    assert!(text.contains("log(0, \"a %s %s\", 1, 2);"), "{text}");
    assert!(text.contains("log(0, \"none\");"), "{text}");
}

#[test]
fn varargs_turned_into_an_array() {
    let files = change_signature(
        r#"
class Sum {
    int su$0m(int[] xs) { return 0; }
    void run(int[] given) {
        sum(1, 2, 3);
        sum(given);
    }
}
"#,
        &[("int sum(int[] xs)", "int sum(int... xs)")],
    )
    .unwrap()
    .unwrap();
    let text = &files[0].1;
    assert!(text.contains("sum(new int[]{1, 2, 3});"), "{text}");
    assert!(text.contains("sum(given);"), "{text}");
}

#[test]
fn overload_resolution_uses_the_old_signature() {
    let files = change_signature(
        r#"
class Box {
    void p$0ut(int a, int b) {}
    void put(String s) {}
    void run() {
        put(1);
        put("s");
    }
}
"#,
        &[("void put(int a, int b)", "void put(int a)")],
    )
    .unwrap()
    .unwrap();
    let text = &files[0].1;
    assert!(text.contains("put(1, 0);"), "{text}");
    assert!(text.contains("put(\"s\");"), "{text}");
}

#[test]
fn nested_calls_are_rewritten_together() {
    let files = change_signature(
        r#"
class Calc {
    int ad$0d(int b, int a) { return a + b; }
    int run() { return add(add(1, 2), 3); }
}
"#,
        &[("int add(int b, int a)", "int add(int a, int b)")],
    )
    .unwrap()
    .unwrap();
    let text = &files[0].1;
    assert!(text.contains("return add(3, add(2, 1));"), "{text}");
}

#[test]
fn not_offered_without_a_signature_change() {
    assert!(change_signature(
        "class Main {\n    void f$0(int a) { int x = 2; }\n}\n",
        &[("int x = 2;", "int x = 1;")],
    )
    .is_none());
    assert!(change_signature("class Main {\n    void f$0(int a) {}\n}\n", &[]).is_none());
}

#[test]
fn types_and_return_types_in_other_packages() {
    let files = change_signature(
        r#"
//- /a/Item.java
package a;
public class Item {}
//- /a/Out.java
package a;
public class Out {}
//- /a/Base.java
package a;
public interface Base {
    Out ma$0ke(Item item);
}
//- /b/Impl.java
package b;

class Impl implements a.Base {
    public Object make(String item) { return null; }
}
"#,
        &[("Out make(Item item)", "Object make(String item)")],
    )
    .unwrap()
    .unwrap();
    let text = file_text(&files, "/b/Impl.java");
    assert!(text.contains("public Out make(Item item)"), "{text}");
    assert!(text.contains("import a.Item;"), "{text}");
    assert!(text.contains("import a.Out;"), "{text}");
}

#[test]
fn renamed_static_method_and_its_static_import() {
    let files = change_signature(
        r#"
//- /a/Util.java
package a;
public class Util {
    public static int tw$0ice(int x) { return x; }
}
//- /b/Main.java
package b;
import static a.Util.doubled;
class Main {
    int f() { return doubled(1) + a.Util.doubled(2); }
}
"#,
        &[("int twice(int x)", "int doubled(int x)")],
    )
    .unwrap()
    .unwrap();
    let text = file_text(&files, "/b/Main.java");
    assert!(text.contains("import static a.Util.twice;"), "{text}");
    assert!(
        text.contains("return twice(1) + a.Util.twice(2);"),
        "{text}"
    );
}

#[test]
fn super_calls_in_overrides() {
    let files = change_signature(
        r#"
//- /Base.java
class Base {
    void hel$0lo(String who, int times) {}
}
//- /Sub.java
class Sub extends Base {
    @Override
    void hello(String who) {
        super.hello(who);
    }
}
"#,
        &[(
            "void hello(String who, int times)",
            "void hello(String who)",
        )],
    )
    .unwrap()
    .unwrap();
    let text = file_text(&files, "/Sub.java");
    assert!(
        text.contains("void hello(String who, int times) {"),
        "{text}"
    );
    assert!(text.contains("super.hello(who, times);"), "{text}");
}

#[test]
fn dialog_info_reads_methods_and_constructors() {
    let fx = fixture(
        "interface Shape {\n    void sc$0ale(String label, double factor, Object... rest) throws java.io.IOException;\n}\n",
    );
    let (file_id, offset) = fx
        .cursor
        .as_ref()
        .map(|(file, offset)| (file.file_id, *offset))
        .unwrap();
    let info = crate::change_signature::change_signature_info(
        &fx.db,
        crate::FilePosition { file_id, offset },
    )
    .unwrap();
    assert!(!info.is_constructor);
    assert_eq!(info.modifier, "public");
    assert_eq!(info.return_type, "void");
    assert_eq!(info.method_name, "scale");
    assert_eq!(info.parameters[2].ty, "Object...");
    assert_eq!(info.exceptions, ["java.io.IOException"]);

    let fx = fixture("class Money {\n    Mon$0ey(long cents) {}\n}\n");
    let (file_id, offset) = fx
        .cursor
        .as_ref()
        .map(|(file, offset)| (file.file_id, *offset))
        .unwrap();
    let info = crate::change_signature::change_signature_info(
        &fx.db,
        crate::FilePosition { file_id, offset },
    )
    .unwrap();
    assert!(info.is_constructor);
    assert_eq!(info.return_type, "");
    assert_eq!(info.method_name, "Money");
}

#[test]
fn dialog_edit_adds_a_parameter_with_the_requested_default() {
    let fx = fixture(
        r#"
class Shape {
    /**
     * @param label the label
     * @param factor the factor
     */
    void sc$0ale(String label, double factor) {}
    void run() { scale("x", 2.0); }
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "scale".to_owned(),
        parameters: vec![
            crate::ChangeSignatureParameterEdit {
                name: "label".to_owned(),
                ty: "String".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "factor".to_owned(),
                ty: "double".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "round".to_owned(),
                ty: "boolean".to_owned(),
                default_value: Some("false".to_owned()),
            },
        ],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(
        text.contains("void scale(String label, double factor, boolean round)"),
        "{text}"
    );
    assert!(text.contains("scale(\"x\", 2.0, false);"), "{text}");
    assert!(text.contains("@param round"), "{text}");
}

/// Renaming a parameter onto a name that a local in the method body already uses is
/// refused: a method-scope local would be a redeclaration, and a rewritten use of the
/// parameter after a nested-block local or inside a lambda with an equal parameter
/// name would re-bind. The same rename is applied when nothing re-binds.
#[test]
fn dialog_edit_refuses_parameter_names_that_collide_with_body_locals() {
    let request = |name: &str| crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "f".to_owned(),
        parameters: vec![crate::ChangeSignatureParameterEdit {
            name: name.to_owned(),
            ty: "int".to_owned(),
            default_value: None,
        }],
        exceptions: Vec::new(),
    };
    // A method-scope local with the new name is a redeclaration after the edit
    let fx = fixture(
        "class Main {\n    void f$0(int a) {\n        int b = 2;\n        System.out.println(a);\n    }\n}\n",
    );
    let mut req = request("b");
    let err = dialog_edit(&fx, &mut req).expect_err("method-scope local collision");
    assert!(err.contains('b'), "{err}");

    // The same redeclaration even when the parameter itself is never used in the body
    let fx = fixture("class Main {\n    void f$0(int a) {\n        int b = 2;\n        System.out.println(\"ok\");\n    }\n}\n");
    let mut req = request("b");
    let err = dialog_edit(&fx, &mut req).expect_err("unused parameter over a method-scope local");
    assert!(err.contains('b'), "{err}");

    // The renamed parameter is used after a same-name local in a nested block
    let fx = fixture(
        "class Main {\n    void f$0(int a) {\n        { int b = 2; System.out.println(a); }\n    }\n}\n",
    );
    let mut req = request("b");
    let err = dialog_edit(&fx, &mut req).expect_err("use after a nested-block local");
    assert!(err.contains('b'), "{err}");

    // The renamed parameter is used inside a lambda with an equal parameter name
    let fx = fixture(
        "class Main {\n    void f$0(int a) {\n        java.util.function.IntUnaryOperator op = b -> a + 1;\n    }\n}\n",
    );
    let mut req = request("b");
    let err = dialog_edit(&fx, &mut req).expect_err("use inside a lambda with an equal parameter");
    assert!(err.contains('b'), "{err}");

    // No use of the renamed parameter inside the equal-name local's scope: legal shadowing
    let fx = fixture(
        "class Main {\n    void f$0(int a) {\n        { int b = 2; }\n        System.out.println(a);\n    }\n}\n",
    );
    let mut req = request("b");
    let files = dialog_edit(&fx, &mut req).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(text.contains("void f(int b) {"), "{text}");
    assert!(text.contains("System.out.println(b);"), "{text}");
}

#[test]
fn dialog_edit_widens_overrides_and_updates_throws() {
    let fx = fixture(
        r#"
class Base {
    void sc$0ale(int x) {}
}
class Sub extends Base {
    @Override
    protected void scale(int x) {}
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: "public".to_owned(),
        return_type: "void".to_owned(),
        method_name: "scale".to_owned(),
        parameters: vec![crate::ChangeSignatureParameterEdit {
            name: "x".to_owned(),
            ty: "int".to_owned(),
            default_value: None,
        }],
        exceptions: vec!["java.io.IOException".to_owned()],
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert_eq!(
        text.matches("public void scale(int x) throws java.io.IOException")
            .count(),
        2,
        "{text}"
    );
}

#[test]
fn implicit_super_calls_get_the_new_arguments() {
    let fx = fixture(
        r#"
class Base {
    Base$0() {}
}
class Sub extends Base {
    Sub() {
    }
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: true,
        modifier: String::new(),
        return_type: String::new(),
        method_name: "Base".to_owned(),
        parameters: vec![crate::ChangeSignatureParameterEdit {
            name: "size".to_owned(),
            ty: "int".to_owned(),
            default_value: None,
        }],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(text.contains("Sub() {\n        super(0);\n    }"), "{text}");
}

#[test]
fn lambdas_follow_the_new_parameter_list() {
    let fx = fixture(
        r#"
interface Fn {
    void app$0ly(int value);
}
class Main {
    void run() {
        Fn explicit = (int v) -> System.out.println(v);
        Fn implicit = x -> System.out.println(x);
    }
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "apply".to_owned(),
        parameters: vec![
            crate::ChangeSignatureParameterEdit {
                name: "value".to_owned(),
                ty: "String".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "twice".to_owned(),
                ty: "boolean".to_owned(),
                default_value: None,
            },
        ],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(text.contains("(String v, boolean twice) ->"), "{text}");
    assert!(text.contains("(x, twice) ->"), "{text}");
}

#[test]
fn javadoc_links_follow_the_new_signature() {
    let fx = fixture(
        r#"
class Shape {
    /** See {@link #sc$0ale(double, String)} and {@link Shape#scale(double, String)}. */
    void scale(double factor, String label) {}
}
class Other {
    /** Calls {@link Shape#scale(double, String)}. */
    void run() {}
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "scale".to_owned(),
        parameters: vec![
            crate::ChangeSignatureParameterEdit {
                name: "label".to_owned(),
                ty: "String".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "factor".to_owned(),
                ty: "int".to_owned(),
                default_value: None,
            },
        ],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let shape = file_text(&files, "/Main.java");
    assert!(shape.contains("{@link #scale(String, int)}"), "{shape}");
    assert!(
        shape.contains("{@link Shape#scale(String, int)}"),
        "{shape}"
    );
    let other = file_text(&files, "/Main.java");
    assert!(
        other.contains("{@link Shape#scale(String, int)}"),
        "{other}"
    );
}

#[test]
fn explicit_type_arguments_are_dropped_when_the_method_stops_being_generic() {
    let files = change_signature(
        r#"
class Util {
    void sc$0ale(String value) {}
    void run() { this.<String>scale("x"); }
}
"#,
        &[("void scale(String value)", "<T> void scale(T value)")],
    )
    .unwrap()
    .unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(text.contains("this.scale(\"x\");"), "{text}");
}

#[test]
fn keeps_method_reference_arguments_when_a_parameter_is_added() {
    let fx = fixture(
        r#"
import java.util.function.BiFunction;
class ObjectUtils {
    static <T> T getIfNull(T object, T defaultValue) { return object; }
    static <T> T getOrDefault(T object, T defaultValue) { return object; }
    static void asser$0tNotNull(BiFunction<Object, Object, Object> getter) {
        getter.apply(null, null);
    }
    static void run() {
        assertNotNull(ObjectUtils::getOrDefault);
        assertNotNull(ObjectUtils::getIfNull);
    }
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "assertNotNull".to_owned(),
        parameters: vec![
            crate::ChangeSignatureParameterEdit {
                name: "getter".to_owned(),
                ty: "BiFunction<Object, Object, Object>".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "description".to_owned(),
                ty: "String".to_owned(),
                default_value: None,
            },
        ],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(
        text.contains("assertNotNull(ObjectUtils::getOrDefault, null);"),
        "{text}"
    );
    assert!(
        text.contains("assertNotNull(ObjectUtils::getIfNull, null);"),
        "{text}"
    );
    assert!(text.contains("static <T> T getIfNull"), "{text}");
}

#[test]
fn dialog_edit_keeps_parameter_annotations_and_final() {
    let fx = fixture(
        r#"
class Shape {
    void sc$0ale(final @Deprecated String label) {}
}
"#,
    );
    let mut request = crate::ChangeSignatureRequest {
        is_constructor: false,
        modifier: String::new(),
        return_type: "void".to_owned(),
        method_name: "scale".to_owned(),
        parameters: vec![
            crate::ChangeSignatureParameterEdit {
                name: "label".to_owned(),
                ty: "String".to_owned(),
                default_value: None,
            },
            crate::ChangeSignatureParameterEdit {
                name: "round".to_owned(),
                ty: "boolean".to_owned(),
                default_value: Some("false".to_owned()),
            },
        ],
        exceptions: Vec::new(),
    };
    let files = dialog_edit(&fx, &mut request).unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(
        text.contains("void scale(final @Deprecated String label, boolean round)"),
        "{text}"
    );
}

#[test]
fn explicit_type_arguments_are_dropped_when_only_the_type_parameter_is_removed() {
    let files = change_signature(
        r#"
class Util {
    void sc$0ale(String value) {}
    void run() { this.<String>scale("x"); }
}
"#,
        &[("void scale(String value)", "<T> void scale(String value)")],
    )
    .unwrap()
    .unwrap();
    let text = file_text(&files, "/Main.java");
    assert!(text.contains("this.scale(\"x\");"), "{text}");
}
