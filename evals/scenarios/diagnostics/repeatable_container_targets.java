// 容器注解能用的位置，可重复注解也都要能用（JLS 9.6.3）；容器少几个位置是合法的。
import static java.lang.annotation.ElementType.*;

import java.lang.annotation.Repeatable;
import java.lang.annotation.Target;

class Containers {
    // 容器比较窄
    @Repeatable(Narrows.class) @Target({ TYPE, METHOD }) @interface Narrow {}
    @Target(METHOD) @interface Narrows { Narrow[] value(); }

    @Narrow @Narrow void uses() {}

    // 重复使用时隐含的容器也要能写在那里（JLS 9.7.5）
    /*@narrow_use*/@Narrow @Narrow static class Used {}
    @Narrow static class UsedOnce {}

    // `TYPE` 包含 `ANNOTATION_TYPE`
    @Repeatable(OnAnnotations.class) @Target(TYPE) @interface OnType {}
    @Target(ANNOTATION_TYPE) @interface OnAnnotations { OnType[] value(); }

    // `TYPE_USE` 包含类型声明和类型参数
    @Repeatable(Declarations.class) @Target(TYPE_USE) @interface Use {}
    @Target({ TYPE, ANNOTATION_TYPE, TYPE_PARAMETER }) @interface Declarations { Use[] value(); }

    @Repeatable(Nowheres.class) @Target(TYPE) @interface Somewhere {}
    @Target({}) @interface Nowheres { Somewhere[] value(); }

    // 容器没写 `@Target`，可重复注解列了 javac 默认的全部位置（不含类型参数）
    @Repeatable(Defaults.class)
    @Target({ TYPE, FIELD, METHOD, PARAMETER, CONSTRUCTOR, LOCAL_VARIABLE, PACKAGE, MODULE, RECORD_COMPONENT })
    @interface Listed {}
    @interface Defaults { Listed[] value(); }

    // 容器比较宽
    /*@wide*/@Repeatable(Wides.class) @Target(METHOD) @interface Wide {}
    @Target({ TYPE, METHOD }) @interface Wides { Wide[] value(); }

    // 只有声明处报错
    @Wide @Wide void wideUses() {}

    /*@on_type*/@Repeatable(Types.class) @Target(ANNOTATION_TYPE) @interface OnAnnotation {}
    @Target(TYPE) @interface Types { OnAnnotation[] value(); }

    /*@methods*/@Repeatable(Methods.class) @Target(TYPE_USE) @interface UseOnly {}
    @Target(METHOD) @interface Methods { UseOnly[] value(); }

    /*@uses*/@Repeatable(Uses.class) @interface Undeclared {}
    @Target(TYPE_USE) @interface Uses { Undeclared[] value(); }

    /*@everywhere*/@Repeatable(Everywhere.class) @Target(METHOD) @interface MethodOnly {}
    @interface Everywhere { MethodOnly[] value(); }
}
//? diag invalid-annotation narrow_use
//? diag invalid-annotation wide
//? diag invalid-annotation on_type
//? diag invalid-annotation methods
//? diag invalid-annotation uses
//? diag invalid-annotation everywhere
//? diag exact
