// 只标 `TYPE_USE` 的注解（JSpecify 的 `@Nullable`）可以写在泛型方法、构造器的类型参数前面。
// 方法返回 `void`，或者注解落在包名上（`@Nullable java.lang.String`）时 javac 不接受。
import java.lang.annotation.ElementType;
import java.lang.annotation.Target;
import java.util.List;

class Repo {
    @Target(ElementType.TYPE_USE)
    @interface Nullable {}

    interface Finder {
        @Nullable <T> T find(Class<T> type);

        @/*@interface_void*/Nullable <T> void clear(Class<T> type);
    }

    static class Impl implements Finder {
        @Nullable <T> Impl(T seed) {}

        @Override
        @Nullable
        public <T> T find(Class<T> type) { return null; }

        public <T> @Nullable T after(Class<T> type) { return null; }

        @Nullable public <T> List<T> list() { return null; }

        @Nullable public <T> T[] array() { return null; }

        @Override
        @/*@generic_void*/Nullable
        public <T> void clear(Class<T> type) {}

        @/*@qualified*/Nullable public <T> java.lang.String qualified() { return null; }

        @/*@qualified_array*/Nullable public <T> java.lang.String[] qualifiedArray() { return null; }

        public <T> java.lang.@Nullable String inner() { return null; }
    }
}
//? diag annotation-not-applicable interface_void
//? diag annotation-not-applicable generic_void
//? diag annotation-not-applicable qualified
//? diag annotation-not-applicable qualified_array
//? diag exact
