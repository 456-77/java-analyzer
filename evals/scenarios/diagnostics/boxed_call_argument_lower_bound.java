import java.util.List;
import java.util.function.BiFunction;

class Main {
    static <U, T> U foldLeft(List<T> items, U zero, BiFunction<? super U, ? super T, ? extends U> f) {
        U acc = zero;
        for (T item : items) {
            acc = f.apply(acc, item);
        }
        return acc;
    }

    static <U, T> List<U> scan(List<T> items, U zero, BiFunction<? super U, ? super T, ? extends U> f) {
        return List.of(foldLeft(items, zero, f));
    }

    static Number mul(Number a, Number b) { return a.longValue() * b.longValue(); }

    static Number product(List<Number> items, Number first) {
        return foldLeft(items, first.longValue(), (acc, n) -> /*@acc*/acc * n.longValue());
    }

    void run(List<String> items, List<Number> numbers, Number first) {
        Object total = foldLeft(items, "".length(), (acc, s) -> acc + s.length());
        // `U` 还有别的约束，是 Number
        Number byRef = foldLeft(numbers, first.longValue(), Main::mul);
        List<Number> scanned = scan(numbers, first.longValue(), (acc, n) -> n);
        System.out.println(product(List.of(2, 3L), 1) + " " + total + " " + byRef + " " + scanned);
    }

    // javac 也报错
    Number numberZero(List<Number> items, Number zero) {
        return foldLeft(items, zero, (acc, n) -> /*@op*/acc * n.longValue());
    }
}
//? hover acc ~ "Long"
//? diag bad-operand op
//? diag exact
