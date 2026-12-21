// 泛型 sealed 层次（GADT 写法）：选择器的类型实参和子类型对父类型的参数化都是具体类型而且
// 不同时，那个子类型不用写（javac 接受）；缺了能出现的子类型仍然要报。
//- /app/Expr.java
package app;

public sealed interface Expr<T> permits Lit, Add, Eq {}
//- /app/Lit.java
package app;

public record Lit(int value) implements Expr<Integer> {}
//- /app/Add.java
package app;

public record Add(Expr<Integer> left, Expr<Integer> right) implements Expr<Integer> {}
//- /app/Eq.java
package app;

public record Eq(Expr<Integer> left, Expr<Integer> right) implements Expr<Boolean> {}
//- /app/Main.java
package app;

class Main {
    int eval(Expr<Integer> e) {
        return switch (e) {
            case Lit l -> l.value();
            case Add a -> eval(a.left()) + eval(a.right());
        };
    }

    boolean test(Expr<Boolean> e) {
        return switch (e) {
            case Eq q -> eval(q.left()) == eval(q.right());
        };
    }

    int missing(Expr<Integer> e) {
        return /*@missing*/switch (e) {
            case Lit l -> l.value();
        };
    }
}
//? diag non-exhaustive-switch missing
//? diag exact
