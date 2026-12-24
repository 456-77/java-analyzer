//! Invert Boolean 的测试。

use test_fixture::fixture;

use crate::{InvertBooleanKind, RefactorSeverity};

fn apply(fx: &test_fixture::Fixture, change: &crate::SourceChange) -> Vec<(String, String)> {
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
    files
}

fn text<'a>(files: &'a [(String, String)], path: &str) -> &'a str {
    files
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, text)| text.as_str())
        .unwrap_or_else(|| panic!("{path} was not changed: {files:?}"))
}

fn position(fx: &test_fixture::Fixture) -> crate::FilePosition {
    let (_, file_id, offset) = fx.position();
    crate::FilePosition { file_id, offset }
}

fn invert(fixture_text: &str, new_name: &str) -> Vec<(String, String)> {
    let fx = fixture(fixture_text);
    let change = crate::assists::invert_boolean_edit(&fx.db, position(&fx), new_name)
        .unwrap_or_else(|problems| panic!("unexpected problems: {problems:?}"));
    apply(&fx, &change)
}

fn problems(fixture_text: &str, new_name: &str) -> Vec<String> {
    let fx = fixture(fixture_text);
    match crate::assists::invert_boolean_edit(&fx.db, position(&fx), new_name) {
        Ok(change) => panic!("expected problems, got {change:?}"),
        Err(problems) => problems
            .into_iter()
            .inspect(|p| assert_eq!(p.severity, RefactorSeverity::Error))
            .map(|p| p.message)
            .collect(),
    }
}

#[test]
fn info_describes_the_symbol_and_suggests_a_name() {
    let fx = fixture(
        r#"
class A {
    boolean enabled$0;
    boolean isReady() { return enabled; }
}
"#,
    );
    let info = crate::assists::invert_boolean_info(&fx.db, position(&fx)).unwrap();
    assert_eq!(info.kind, InvertBooleanKind::Field);
    assert_eq!(info.name, "enabled");
    assert_eq!(info.suggested_name, "notEnabled");
    assert!(info.problems.is_empty());

    let fx = fixture(
        r#"
class A {
    boolean isRea$0dy() { return true; }
}
"#,
    );
    let info = crate::assists::invert_boolean_info(&fx.db, position(&fx)).unwrap();
    assert_eq!(info.kind, InvertBooleanKind::Method);
    assert_eq!(info.suggested_name, "isNotReady");
}

#[test]
fn info_is_null_for_a_non_boolean_symbol() {
    let fx = fixture(
        r#"
class A {
    int cou$0nt;
}
"#,
    );
    assert!(crate::assists::invert_boolean_info(&fx.db, position(&fx)).is_none());
}

#[test]
fn info_lists_usages_that_cannot_be_rewritten() {
    let fx = fixture(
        r#"
class A {
    boolean do$0ne;
    void f(boolean other) { done &= other; }
}
"#,
    );
    let info = crate::assists::invert_boolean_info(&fx.db, position(&fx)).unwrap();
    assert_eq!(info.problems.len(), 1, "{:?}", info.problems);
    assert!(info.problems[0].message.contains("&="));
}

#[test]
fn inverts_a_local_variable() {
    let files = invert(
        r#"
class A {
    void f(int a, int b) {
        boolean sa$0me = a == b;
        if (same) {
            same = false;
        }
        if (!same) {
            System.out.println(same && a > 0);
        }
    }
}
"#,
        "different",
    );
    assert_eq!(
        text(&files, "/Main.java"),
        r#"class A {
    void f(int a, int b) {
        boolean different = a != b;
        if (!different) {
            different = true;
        }
        if (different) {
            System.out.println(!different && a > 0);
        }
    }
}
"#
    );
}

#[test]
fn preserves_nan_when_inverting_float_and_boxed_relational_values() {
    let files = invert(
        r#"
class A {
    boolean less$0(double a, float b, Double c, Float d, int i, Long l) {
        if (i == 0) return a < b;
        if (i == 1) return b > a;
        if (i == 2) return c <= i;
        if (i == 3) return l >= d;
        if (i == 4) return i < l;
        if (i == 5) return a == b;
        if (i == 6) return a != b;
        return a < l;
    }
    boolean run() { return less(Double.NaN, Float.NaN, Double.NaN, Float.NaN, 0, 1L); }
}
"#,
        "notLess",
    );
    let text = text(&files, "/Main.java");
    for expected in [
        "return !(a < b);",
        "return !(b > a);",
        "return !(c <= i);",
        "return !(l >= d);",
        "return i >= l;",
        "return a != b;",
        "return a == b;",
        "return !(a < l);",
        "return !notLess(Double.NaN, Float.NaN, Double.NaN, Float.NaN, 0, 1L);",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
}

#[test]
fn unknown_relational_operands_are_negated_conservatively() {
    let files = invert(
        "class A { void f(Missing x, int y) { boolean ok$0 = x < y; if (ok) {} } }",
        "notOk",
    );
    assert!(text(&files, "/Main.java").contains("boolean notOk = !(x < y);"));
}

#[test]
fn floating_relational_parameter_arguments_are_negated_in_callers() {
    let files = invert(
        r#"
class A {
    boolean choose(boolean re$0ady) { return ready; }
    boolean caller(Double x, float y) { return choose(x >= y); }
}
"#,
        "notReady",
    );
    assert!(text(&files, "/Main.java").contains("choose(!(x >= y))"));
}

#[test]
fn inverts_a_field_with_usages_in_another_file() {
    let files = invert(
        r#"
//- /p/Flags.java
package p;
public class Flags {
    public boolean visi$0ble;
    public boolean shown = true;
    void hide() { visible = shown || visible; }
}
//- /p/Main.java
package p;
class Main {
    boolean run(Flags flags) {
        flags.visible = true;
        return flags.visible;
    }
}
"#,
        "hidden",
    );
    assert_eq!(
        text(&files, "/p/Flags.java"),
        r#"package p;
public class Flags {
    public boolean hidden = true;
    public boolean shown = true;
    void hide() { hidden = !(shown || !hidden); }
}
"#
    );
    assert_eq!(
        text(&files, "/p/Main.java"),
        r#"package p;
class Main {
    boolean run(Flags flags) {
        flags.hidden = false;
        return !flags.hidden;
    }
}
"#
    );
}

#[test]
fn inverts_a_parameter_and_the_arguments_of_every_call() {
    let files = invert(
        r#"
class A {
    void draw(int x, boolean fil$0led) {
        if (filled) { x++; }
    }
    void run(boolean b) {
        draw(1, true);
        draw(2, !b);
        this.draw(3, b);
    }
}
"#,
        "outline",
    );
    assert_eq!(
        text(&files, "/Main.java"),
        r#"class A {
    void draw(int x, boolean outline) {
        if (!outline) { x++; }
    }
    void run(boolean b) {
        draw(1, false);
        draw(2, b);
        this.draw(3, !b);
    }
}
"#
    );
}

#[test]
fn inverts_a_method_with_an_override() {
    let files = invert(
        r#"
//- /p/Shape.java
package p;
public class Shape {
    public boolean isEm$0pty() {
        return false;
    }
}
//- /p/Square.java
package p;
public class Square extends Shape {
    int side;
    @Override
    public boolean isEmpty() {
        if (side == 0) return true;
        return super.isEmpty();
    }
}
//- /p/Main.java
package p;
class Main {
    void run(Shape s) {
        if (!s.isEmpty()) {
            System.out.println(s.isEmpty());
        }
    }
}
"#,
        "isNotEmpty",
    );
    assert_eq!(
        text(&files, "/p/Shape.java"),
        r#"package p;
public class Shape {
    public boolean isNotEmpty() {
        return true;
    }
}
"#
    );
    assert_eq!(
        text(&files, "/p/Square.java"),
        r#"package p;
public class Square extends Shape {
    int side;
    @Override
    public boolean isNotEmpty() {
        if (side == 0) return false;
        return super.isNotEmpty();
    }
}
"#
    );
    assert_eq!(
        text(&files, "/p/Main.java"),
        r#"package p;
class Main {
    void run(Shape s) {
        if (s.isNotEmpty()) {
            System.out.println(!s.isNotEmpty());
        }
    }
}
"#
    );
}

#[test]
fn returns_inside_lambdas_are_left_alone() {
    let files = invert(
        r#"
import java.util.function.Supplier;
class A {
    int n;
    boolean bi$0g() {
        Supplier<Boolean> s = () -> { return n > 1; };
        return n > 10;
    }
}
"#,
        "small",
    );
    assert_eq!(
        text(&files, "/Main.java"),
        r#"import java.util.function.Supplier;
class A {
    int n;
    boolean small() {
        Supplier<Boolean> s = () -> { return n > 1; };
        return n <= 10;
    }
}
"#
    );
}

#[test]
fn never_produces_a_double_negation() {
    let files = invert(
        r#"
class A {
    void f(boolean a) {
        boolean o$0k = !a;
        ok = !(ok);
        boolean copy = !ok;
    }
}
"#,
        "bad",
    );
    assert_eq!(
        text(&files, "/Main.java"),
        r#"class A {
    void f(boolean a) {
        boolean bad = a;
        bad = !bad;
        boolean copy = bad;
    }
}
"#
    );
}

#[test]
fn refuses_compound_assignments() {
    let messages = problems(
        r#"
class A {
    void f(boolean a, boolean b) {
        boolean al$0l = true;
        all &= a;
        all |= b;
    }
}
"#,
        "notAll",
    );
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[0].contains("&="), "{messages:?}");
    assert!(messages[1].contains("|="), "{messages:?}");
}

#[test]
fn refuses_method_references() {
    let messages = problems(
        r#"
import java.util.function.BooleanSupplier;
class A {
    boolean rea$0dy() { return true; }
    BooleanSupplier s = this::ready;
}
"#,
        "busy",
    );
    assert_eq!(messages.len(), 1, "{messages:?}");
}

#[test]
fn reports_a_name_clash_and_an_invalid_name() {
    let fixture_text = r#"
class A {
    void f() {
        boolean op$0en = true;
        boolean closed = false;
        System.out.println(open || closed);
    }
}
"#;
    let messages = problems(fixture_text, "closed");
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("closed"), "{messages:?}");

    let messages = problems(fixture_text, "class");
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("class"), "{messages:?}");
}

#[test]
fn refuses_functional_interface_methods_and_anonymous_class_parameters() {
    let messages = problems(
        r#"
interface Check {
    boolean pas$0ses(int n);
}
class A {
    Check c = n -> n > 0;
}
"#,
        "fails",
    );
    assert_eq!(messages.len(), 1, "{messages:?}");

    let messages = problems(
        r#"
class A {
    Object run() {
        return new Object() {
            boolean f(boolean fl$0ag) { return flag; }
        };
    }
}
"#,
        "notFlag",
    );
    assert_eq!(messages.len(), 1, "{messages:?}");
}

#[test]
fn renames_doc_mentions_without_negating_them() {
    let files = invert(
        r#"
class A {
    /** See {@link #isOn()}. */
    boolean is$0On() { return true; }
    void f() { if (isOn()) {} }
}
"#,
        "isOff",
    );
    assert_eq!(
        text(&files, "/Main.java"),
        r#"class A {
    /** See {@link #isOff()}. */
    boolean isOff() { return false; }
    void f() { if (!isOff()) {} }
}
"#
    );
}

#[test]
fn refuses_names_that_need_a_qualifier() {
    let messages = problems(
        r#"
class A {
    boolean notReady;
    boolean f(boolean re$0ady) { return ready && notReady; }
}
"#,
        "notReady",
    );
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(!messages[0].contains("Lombok"), "{messages:?}");
}
