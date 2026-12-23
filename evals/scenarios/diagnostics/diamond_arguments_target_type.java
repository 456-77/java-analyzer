import java.util.Arrays;
import java.util.List;

// Several diamond arguments bound to one type parameter take their type arguments from the
// target type together.
class Main {
    interface Kind {}
    enum Basic implements Kind { A, B }
    static class Pair<L, R> {}
    static class Fixed<L, R> extends Pair<L, R> { Fixed(L l, R r) {} }
    static class Other<L, R> extends Pair<L, R> { Other(L l, R r) {} }

    @SafeVarargs
    static <E> List<E> listOf(E... items) { return Arrays.asList(items); }
    static <E> List<E> both(E a, E b) { return Arrays.asList(a, b); }

    List<Pair<Kind, Pair<String, String>>> nested() {
        return listOf(new Fixed<>(Basic.A, new Fixed<>("a", "b")), new Fixed<>(Basic.B, new Fixed<>("c", "d")));
    }
    List<Pair<Kind, String>> fixedArity() { return both(new Fixed<>(Basic.A, "a"), new Fixed<>(Basic.B, "b")); }
    List<Pair<Kind, String>> twoClasses() { return both(new Fixed<>(Basic.A, "a"), new Other<>(Basic.B, "b")); }
    List<Pair<Number, String>> twoNumbers() { return both(new Fixed<>(1, "a"), new Fixed<>(2.0, "b")); }
    List<Pair<Kind, String>> withVariable(Fixed<Kind, String> v) { return both(v, new Other<>(Basic.B, "b")); }

    List<Pair<Kind, String>> wrongArgument() {
        return both(new Fixed<>(Basic.A, "a"), new Fixed<>(/*@arg*/"x", "b"));
    }
    List<Pair<Kind, String>> wrongVariable(Fixed<Basic, String> v) {
        return /*@var*/both(new Fixed<>(Basic.A, "a"), v);
    }
}
//? diag type-mismatch arg
//? diag type-mismatch var
//? diag exact
