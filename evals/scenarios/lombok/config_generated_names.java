//- /lombok.config
# 生成的构建器和字段名常量的名字
lombok.builder.className = Builder
lombok.fieldNameConstants.innerTypeName = Columns
lombok.fieldNameConstants.uppercase = true
//- /tpl/lombok.config
lombok.builder.className = Make*
clear lombok.fieldNameConstants.innerTypeName
lombok.fieldNameConstants.uppercase = false
//- /lombok/Builder.java
package lombok;
public @interface /*@builder*/Builder { String builderClassName() default ""; String builderMethodName() default "builder"; @interface Default {} }
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants { boolean asEnum() default false; String innerTypeName() default ""; }
//- /app/User.java
package app;

import lombok.experimental.FieldNameConstants;

@lombok.Builder
@FieldNameConstants
public class User {
    String /*@first_name*/firstName;
    int age;

    static User adult(User.Builder builder) {
        return builder.age(18).build();
    }
}
//- /app/Json.java
package app;

// 常见的写法：给生成的构建器类补一段声明，好在上面加注解
@lombok.Builder
public class Json {
    String /*@text*/text;
    @lombok.Builder.Default
    int /*@json_size*/size = 1;

    public static class Builder {
        public Builder twice(String s) {
            /*@text_write*/text = s + s;
            size$value = 2;
            size$set = true;
            return this;
        }
    }
}
//- /app/Named.java
package app;

import lombok.experimental.FieldNameConstants;

// 注解上写了的参数优先于 lombok.config
@lombok.Builder(builderClassName = "NamedMaker")
@FieldNameConstants(innerTypeName = "Keys", asEnum = true)
public class Named {
    String fullName;
}
//- /app/Partial.java
package app;

import lombok.experimental.FieldNameConstants;

// 手写了一部分的枚举：常量仍然是生成的
@FieldNameConstants(innerTypeName = "Keys", asEnum = true)
public class Partial {
    String fullName;

    enum Keys {}
}
//- /app/Animal.java
package app;

import lombok.experimental.SuperBuilder;

@SuperBuilder
public class Animal {
    String name;
}
//- /app/Dog.java
package app;

import lombok.experimental.SuperBuilder;

@SuperBuilder
public class Dog extends Animal {
    int bark;
}
//- /app/Team.java
package app;

import lombok.Builder;

// 生成的 `Team.Builder` 不遮蔽类体里的注解 `@Builder.Default`
@lombok.Builder
public class Team {
    @/*@default_outer*/Builder./*@default_name*/Default
    int size = 1;

    static Team of(/*@generated*/Builder builder) {
        return builder.size(2).build();
    }
}
//- /tpl/Order.java
package tpl;

import lombok.experimental.FieldNameConstants;

@FieldNameConstants
public class Order {
    String orderId;

    @lombok.Builder
    static Order create(String orderId) { return new Order(); }

    @lombok.Builder(builderMethodName = "label")
    static String label(int width) { return ""; }

    static Order one(Order.MakeOrder maker, Order.MakeString text) {
        return maker.orderId(text.width(1).build()).build();
    }
}
//- /app/Main.java
package app;

class Main {
    static final String COLUMN = User.Columns./*@first_const*/FIRST_NAME;

    void run() {
        User.Builder b = User.builder()./*@set_first*/firstName("x");
        User user = User.adult(b);
        Json json = new Json.Builder().twice("x")./*@text_call*/text("y").build();
        Named.NamedMaker maker = Named.builder();
        Partial.Keys partial = Partial.Keys./*@partial_const*/FULL_NAME;
        Named.Keys key = Named.Keys./*@enum_const*/FULL_NAME;
        Dog.Builder<?, ?> dogs = Dog.builder();
        Dog dog = dogs.name("rex").bark(3).build();
        String id = tpl.Order.Fields.orderId;
        String age = User.Columns./*@columns*/AGE;
    }
}
//? diag exact
//? refs text = text_write text_call
//? rename text body ; has "String body;" ; has "body = s + s;" ; has ".body(\"y\")"
//? rename json_size width ; has "int width = 1;" ; has "width$value = 2;" ; has "width$set = true;"
//? def set_first -> first_name
//? def first_const -> first_name
//? def default_outer -> builder
//? complete default_name has Default
//? rename generated Maker ; fails
//? rename first_const NAME ; fails
//? rename enum_const TITLE ; fails
//? rename partial_const TITLE ; fails
//? complete columns has FIRST_NAME AGE
//? complete columns lacks firstName age
//? rename first_name givenName ; has "String givenName;" ; has "User.builder().givenName(\"x\")"
