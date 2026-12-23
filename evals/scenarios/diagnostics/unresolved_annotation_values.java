//- /app/Verb.java
package app;
public enum Verb { GET, POST }
//- /app/Map.java
package app;
public @interface Map {
    Verb[] method() default {};
    int code() default 0;
    String name() default "";
    Class<?> type() default Object.class;
    Sub sub() default @Sub;
}
//- /app/Sub.java
package app;
public @interface Sub { int value() default 0; }
//- /app/Codes.java
package app;
public interface Codes { int INHERITED = 1; class Nested { public static final int DEEP = 2; } }
//- /app/Main.java
package app;

import static app.Verb.POST;

import gen./*@import*/Missing;

@Map(method = Verb./*@on_class*/NOPE)
class Main implements Codes {
    static final int OWN = 3;

    @Map(method = Verb./*@single*/NOPE) void a() {}
    @Map(method = {Verb.GET, Verb./*@in_array*/NOPE, /*@simple*/PUT}) void b() {}
    @Map(code = 1 + Codes./*@in_binary*/NOPE) int c;
    @Map(name = Integer./*@library*/NOPE) void d() {}
    @Map(sub = @Sub(Codes./*@nested*/NOPE)) void g(@Sub(/*@param*/NOPE) int p) {}

    @Map(method = {Verb.GET, POST}, code = OWN + INHERITED + Nested.DEEP + Codes.Nested.DEEP, name = "a" + OWN,
        type = Nested.class, sub = @Sub(Main.OWN))
    void valid(@Sub(app.Codes.INHERITED) int p) {
        final int local = 1;
        @Sub(local) int q = p;
    }

    /** 可能是没有读到的类：Kotlin 源码、还没生成的代码。 */
    @Map(type = Generated.class, code = Generated.CODE) void generated(@Map(type = app.Generated.class) int p) {}

    /** 已经在 import 上报过。 */
    @Map(type = Missing.class, code = Missing.CODE) void imported() {}

    enum Inner { @Sub(OWN) A, @Sub(/*@on_constant*/NOPE) B }
}
//- /app/Scopes.java
package app;
import java.util.Map;
/** 名字要按注解所在的位置解析。 */
class Scopes<T> {
    /** 类头看不见类自己的字段。 */
    @Sub(Integer.MAX_VALUE) class Header { String Integer; }
    /** 方法自己的类型参数遮蔽类的。 */
    @Sub(T.INHERITED) <T extends Codes> void method() {}
    /** 类字面量里只有类型名。 */
    String Map;
    @app.Map(type = Map.Entry.class) void literal() {}
    /** 别的初始化块里的局部类。 */
    static { class Long {} }
    @Sub((int) Long.MAX_VALUE) int field;
    /** 初始化式里的局部常量。 */
    int inSwitch = switch (0) {
        default:
            final int LOCAL = 1;
            @Sub(LOCAL) int i = LOCAL;
            yield i;
    };
    /** 匿名类和枚举常量的类体。 */
    Object anonymous = new Object() { static final int OWN = 1; @Sub(OWN) int i; };
    enum Body { A { static final int OWN = 1; @Sub(OWN) int i; } }
}
class Twin {}
/** 组件看得见记录的成员类，看不见后面初始化块里的局部类。 */
record Component(@Sub(Twin.KEY) int i) {
    static class Twin { static final int KEY = 1; }
    static { class Twin {} }
}
//- /app/Partial.java
package app;
class Partial extends /*@unread_super*/Unread {}
//- /app/UsesPartial.java
package app;
import static app.Partial.*;
/** 名字可能来自没有读到的父类型。 */
class UsesPartial {
    @Map(code = INHERITED_CONSTANT) void a() {}
    @Map(code = Partial.INHERITED_CONSTANT) void b() {}
}
//- /app/Inherits.java
package app;
/** `Twin` 可能是从没有读到的父类型继承来的成员类。 */
class Inherits extends Partial {
    @Sub(Twin.INHERITED_CONSTANT) int i;
    @Sub(app.Twin./*@qualified*/NOPE) int j;
}
//- /app/Imports.java
package app;
import static app.Partial.Twin;
class Imports { @Sub(Twin.IMPORTED_CONSTANT) int i; }
//? diag unresolved-type unread_super
//? diag unresolved-field qualified
//? diag unresolved-field on_class
//? diag unresolved-field single
//? diag unresolved-field in_array
//? diag unresolved-name simple
//? diag unresolved-field in_binary
//? diag unresolved-field library
//? diag unresolved-field nested
//? diag unresolved-name param
//? diag unresolved-name on_constant
//? diag unresolved-import import
//? diag exact
