// 类型参数后面的注解也可以接 `void`；它是方法的注解，只标 `TYPE_USE` 的不能写在这里。
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;

class Repo {
    @Target(ElementType.TYPE_USE)
    @interface Nullable {}

    @Target(ElementType.METHOD)
    @interface Audited {
        String[] value() default {};
    }

    interface Store {
        <T> @Audited void put(T item);

        default <T> @Deprecated void drop(T item) {}
    }

    static class Impl implements Store {
        public <T> @Override void put(T item) {}

        static <T extends Exception> @Audited({"a", "b"}) @java.lang.Deprecated void fail(T error) throws T {}

        @SafeVarargs
        static <T> @Audited void all(T... items) {}

        <T> @/*@type_use*/Nullable void clear(T item) {}

        <T> @Audited /*@twice*/@Audited void twice(T item) {}

        <T> @Audited void early(T item) {
            if (item == null) return;
            return /*@value*/1;
        }

        void use() {
            put("");
            this.<String>clear("");
            all(1, 2);
        }
    }
}
//? diag annotation-not-applicable type_use
//? diag invalid-annotation twice
//? diag type-mismatch value
//? diag exact
