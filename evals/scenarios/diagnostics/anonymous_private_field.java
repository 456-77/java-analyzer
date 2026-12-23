import java.util.Optional;

class Producer<K> {
    private Optional<K> source;
    Optional<K> shared;

    void stop() { }

    static void close(AutoCloseable resource) { }

    static <K> Producer<K> parameter(AutoCloseable source) {
        return new Producer<>() {
            @Override
            void stop() {
                close(source);
                Runnable later = () -> close(source);
            }
        };
    }

    static <K> Producer<K> local() {
        AutoCloseable source = null;
        return new Producer<>() {
            @Override
            void stop() {
                close(source);
            }
        };
    }

    Producer<K> enclosing() {
        return new Producer<>() {
            @Override
            void stop() {
                Optional<K> own = source;
            }
        };
    }

    static <K> Producer<K> fail(AutoCloseable source, AutoCloseable shared) {
        return new Producer<>() {
            @Override
            void stop() {
                source./*@parameter*/isPresent();
                close/*@inherited*/(shared);
            }
        };
    }

    Producer<Integer> other() {
        return new Producer<>() {
            Optional<K> same = source;
            String different = /*@outer*/source;
        };
    }

    static Producer<String> nested(String source) {
        return new Producer<>() {
            class Part extends Other {
                Optional<?> value = source;
            }
        };
    }
}

class Other {
    Optional<?> source;
}

class Slot<A> {
    protected A held;

    static class Cell<B> extends Slot<B> {
        private B held;
    }

    Cell<String> fill() {
        return new Cell<>() {
            {
                held = "a";
            }
        };
    }
}
//? diag unresolved-method parameter
//? diag argument-mismatch inherited
//? diag type-mismatch outer
//? diag exact
