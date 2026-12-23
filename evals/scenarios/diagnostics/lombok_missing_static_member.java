//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Builder.java
package lombok;
public @interface Builder { String builderClassName() default ""; }
//- /lombok/Synchronized.java
package lombok;
public @interface Synchronized {}
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants {}
//- /lombok/extern/slf4j/Slf4j.java
package lombok.extern.slf4j;
public @interface Slf4j {}
//- /org/slf4j/Logger.java
package org.slf4j;
public interface Logger { void info(String message); }
//- /domain/Status.java
package domain;

import lombok.Getter;

@Getter
public enum Status {
    ACTIVE(1),
    SUSPENDED(2);

    private final Integer code;

    Status(Integer code) { this.code = code; }
}
//- /domain/Limits.java
package domain;

import lombok.Getter;

@Getter
public class Limits {
    public static final int MAX = 10;
    private int current;
}
//- /domain/Child.java
package domain;

public class Child extends Limits {}
//- /domain/Named.java
package domain;

import lombok.Getter;
import lombok.experimental.FieldNameConstants;

@Getter
@FieldNameConstants
public class Named { private String title; }
//- /domain/NamedChild.java
package domain;

import lombok.Getter;

@Getter
public class NamedChild extends Named {}
//- /domain/Built.java
package domain;

import lombok.Builder;
import lombok.Getter;

@Getter
public class Built {
    private final int size;

    @Builder
    Built(int size) { this.size = size; }
}
//- /domain/GenericBuilt.java
package domain;

import lombok.Builder;
import lombok.Getter;

@Getter
public class GenericBuilt {
    private int size;

    public static <T> @Builder(builderClassName = "Late") GenericBuilt of(T size) { return new GenericBuilt(); }
}
//- /lombok/experimental/UtilityClass.java
package lombok.experimental;
public @interface UtilityClass {}
//- /domain/Factory.java
package domain;

import lombok.Builder;
import lombok.experimental.UtilityClass;

@UtilityClass
public class Factory {
    @Builder(builderClassName = "Maker")
    int make(Limits Maker) { return 0; }

    /** Lombok 往手写的构建器里补字段 Maker，和类同名。 */
    static class Maker {
        int read() { return Maker.MAX; }
    }
}
//- /lombok.config
lombok.builder.className = *Maker
//- /app/Main.java
package app;

import domain.*;
import java.util.function.Function;
import lombok.Getter;
import lombok.Synchronized;
import lombok.extern.slf4j.Slf4j;

@Slf4j
class Main {
    void update(Integer code) {}

    void run() {
        update(Status.ACTIVE.getCode());
        update(Status./*@constant*/SUSPENDED1.getCode());
        Object o = Status./*@bare*/MISSING;
        int max = Limits.MAX + Child.MAX;
        int min = Limits./*@field*/MIN + Child./*@inherited*/MIN;
    }

    /** 从值上访问字段也一样；带 `@Builder` 的类型仍然不报。 */
    void values(Limits limits, Child child, Built built) {
        int ok = limits.MAX + limits.getCurrent();
        Object a = limits./*@value*/gone;
        Object b = child./*@inherited_value*/gone;
        Object c = built.gone;
    }

    /** Lombok 生成的静态成员，名字不一定算得准：不报。 */
    void generated() {
        Object a = Named.Fields.title;
        Object b = NamedChild.Fields.title;
        Object c = (Function<Built.BuiltMaker, Built>) Built.BuiltMaker::build;
        Object d = Guarded.$LOCK;
        Object e = GenericBuilt.Late.class;
    }
}

@Getter
class Guarded {
    private int value;

    @Synchronized
    static void touch() {}
}
//? diag unresolved-field constant
//? diag unresolved-field bare
//? diag unresolved-field field
//? diag unresolved-field inherited
//? diag unresolved-field value
//? diag unresolved-field inherited_value
//? diag exact
