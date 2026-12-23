// 自己声明的 `@Target` 不限制注解能用在哪里。
import java.lang.annotation.ElementType;
import java.lang.annotation.Repeatable;

@interface Target {
    ElementType[] value();
}

@Target(ElementType.TYPE)
@Repeatable(Tags.class)
@interface Tag {}

@interface Tags {
    Tag[] value();
}

class Tagged {
    @Tag @Tag void method() {}
}

@Target(ElementType.TYPE)
@java.lang.annotation.Target(ElementType.METHOD)
@interface Both {
    Marked[] value();
}

@java.lang.annotation.Target(ElementType.METHOD)
@Repeatable(Both.class)
@interface Marked {}

class Outer {
    @interface Target {
        int[] value();
    }

    @Target({})
    @Repeatable(Inners.class)
    @interface Inner {}

    @interface Inners {
        Inner[] value();
    }
}

// javac 不检查记录组件上隐含的容器。
@Repeatable(Nowheres.class)
@interface Nowhere {}

@java.lang.annotation.Target({})
@interface Nowheres {
    Nowhere[] value();
}

record Point(@Nowhere @Nowhere int x) {}
//? diag none
