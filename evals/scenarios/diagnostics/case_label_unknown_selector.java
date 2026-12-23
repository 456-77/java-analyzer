//- /Main.java
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.function.Consumer;

interface First { int BOTH = 3; }
interface Second { int BOTH = 4; }

class Main implements First, Second {
    enum Kind { A, B, open, LIMIT, OTHER, BOTH; static final Kind PLAIN = A; }
    record Out(Kind kind, List<Kind> kinds) {}
    static final int LIMIT = 1;
    static final int OTHER = 1;

    CompletableFuture<Out> make() { return null; }

    /** `o` 的类型推不出来：`case` 里的简单名可能是枚举常量。 */
    void unknown(CompletableFuture<Boolean> ready, int open) {
        ready.thenCompose(ok -> {
            if (!ok) {
                return CompletableFuture.failedFuture(new IllegalStateException());
            }
            return make();
        }).thenAccept(o -> {
            switch (o.kind()) {
                case A, B -> {}
                case open -> {}
                case LIMIT -> {}
                case OTHER -> {}
                case BOTH -> {}
                case /*@twice*/LIMIT -> {}
            }
            for (var kind : o.kinds()) {
                switch (kind) {
                    case A:
                        break;
                    default:
                }
            }
        });
    }

    static <T> Consumer<T> wrap(Consumer<T> consumer) { return consumer; }
    static <T> void run(T value, Consumer<T> consumer) {}

    /** lambda 推断到第二遍才知道 `o` 的类型。 */
    void known_later(Out out) {
        run(out, wrap(o -> {
            switch (o.kind()) {
                case /*@later*/NOPE -> {}
                case /*@plain*/PLAIN -> {}
                default -> {}
            }
        }));
    }

    /** 类型已知时照常报。 */
    void known(Kind kind, int i, int open, String s) {
        switch (kind) {
            case A -> {}
            case /*@enum*/NOPE -> {}
            default -> {}
        }
        switch (i) {
            case /*@int*/NOPE -> {}
            case /*@variable*/open -> {}
            case /*@ambiguous*/BOTH -> {}
            case LIMIT -> {}
            case /*@duplicate*/OTHER -> {}
            default -> {}
        }
        switch (s) {
            case /*@string*/NOPE -> {}
            default -> {}
        }
    }
}
//? diag duplicate-case-label twice
//? diag ambiguous-field ambiguous
//? diag unresolved-name later
//? diag unresolved-name plain
//? diag non-constant-case-label plain
//? diag unresolved-name enum
//? diag unresolved-name int
//? diag unresolved-name string
//? diag non-constant-case-label variable
//? diag duplicate-case-label duplicate
//? diag exact
