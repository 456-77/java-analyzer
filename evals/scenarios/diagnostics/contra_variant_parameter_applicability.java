// A parameter type `Comparator<? super T>` accepts `Comparator<? super Integer>`: the argument
// only bounds `T` from above, and that bound is resolved after applicability has been decided,
// so the fixed-arity overload is chosen over the varargs one. javac accepts the first five
// calls and rejects the last one, whose target type lies outside that bound.
import java.util.Comparator;

interface Sorted<T> { }

class Sets {
    static <T> Sorted<T> of() { return null; }
    static <T> Sorted<T> of(Comparator<? super T> comparator) { return null; }
    static <T> Sorted<T> of(T... items) { return null; }
}

class Use {
    Sorted<Integer> f(Comparator<? super Integer> comparator) {
        return Sets.of(comparator);
    }

    void g(Comparator<? super Integer> comparator) {
        Sorted<Integer> a = Sets.of(comparator);
        Comparator<Object> byObject = null;
        Sorted<String> b = Sets.of(byObject);
        Comparator<? super Number> byNumber = null;
        Sorted<Integer> c = Sets.of(byNumber);
        Sorted<String> d = Sets.of("a", "b");

        Sorted<String> bad = Sets.of(/*@bad*/comparator);
    }
}
//? diag type-mismatch bad
//? diag exact
