//- /lombok/Data.java
package lombok;
public @interface Data { String staticConstructor() default ""; }
//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/experimental/Delegate.java
package lombok.experimental;
public @interface Delegate {}
//- /lombok/experimental/Accessors.java
package lombok.experimental;
public @interface Accessors { boolean chain() default false; boolean fluent() default false; }
//- /domain/Order.java
package domain;

import lombok.Data;

@Data
public class Order {
    private String str;
    private Long orderId;
    private boolean isActive;
}
//- /domain/Special.java
package domain;

import lombok.Getter;

@Getter
public class Special extends Order { private int level; }
//- /domain/Chained.java
package domain;

import lombok.Data;
import lombok.experimental.Accessors;

@Data
@Accessors(chain = true)
public class Chained { private String title; }
//- /domain/Built.java
package domain;

import lombok.Builder;
import lombok.Data;

@Data
@Builder
public class Built { private String title; }
//- /domain/Named.java
package domain;

import lombok.Data;

@Data(staticConstructor = Named.FACTORY)
public class Named {
    static final String FACTORY = "create";
    private String title;
}
//- /domain/Wrapping.java
package domain;

import java.util.List;
import lombok.Data;
import lombok.experimental.Delegate;

@Data
public class Wrapping { @Delegate private List<String> items; }
//- /app/Main.java
package app;

import domain.*;
import java.util.function.Function;

class Main {
    void take(Object value) {}

    void run(Order order, Special special, Chained chained, Built built) {
        take(order.getStr());
        take(order./*@removed*/getTest1());
        take(order./*@partial*/getId());
        order./*@setter*/setTest1("x");
        Function<Order, Object> f = Order::/*@reference*/getTest1;
        take(special.getLevel() + special.getStr());
        take(special./*@inherited*/getTest1());
        chained.setTitle("x").setTitle("y");
        chained./*@chained*/setTest1("x");
        take(built.getTitle());
        take(built./*@built*/getTest1());
        take(Built.builder().title("x").build());
        order./*@plain*/refresh();
    }

    /** Lombok 生成的名字不一定算得准：不报。 */
    void uncertain(Order order, Wrapping wrapping) {
        take(order.getActive());
        take(order.getIsActive());
        take(Named.create("x"));
        take(wrapping.size());
        take(wrapping.getTest1());
    }
}
//? diag unresolved-method removed
//? diag unresolved-method partial
//? diag unresolved-method setter
//? diag unresolved-method reference
//? diag unresolved-method inherited
//? diag unresolved-method chained
//? diag unresolved-method built
//? diag unresolved-method plain
//? diag exact
