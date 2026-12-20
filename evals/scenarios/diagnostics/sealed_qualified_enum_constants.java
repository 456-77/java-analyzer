// sealed 类型的 switch 用限定名写全枚举常量时算穷尽（javac 接受），层次分在几个文件里也一样；
// 缺一个常量仍然要报；静态导入的 `ONE` 和 `Unit.ONE` 算重复。
//- /app/Shape.java
package app;

public sealed interface Shape permits Unit, Box {}
//- /app/Unit.java
package app;

public enum Unit implements Shape { ONE, TWO }
//- /app/Box.java
package app;

public record Box(int size) implements Shape {}
//- /app/Main.java
package app;

class Main {
    int all(Shape s) {
        return switch (s) {
            case Unit.ONE -> 1;
            case Unit.TWO -> 2;
            case Box b -> b.size();
        };
    }

    int missing(Shape s) {
        return /*@missing*/switch (s) {
            case Unit.ONE -> 1;
            case Box b -> b.size();
        };
    }
}
//- /app/Dup.java
package app;

import static app.Unit.ONE;

class Dup {
    int twice(Shape s) {
        return switch (s) {
            case ONE -> 1;
            case /*@dup*/Unit.ONE -> 2;
            case Unit.TWO -> 3;
            case Box b -> b.size();
        };
    }
}
//? diag non-exhaustive-switch missing
//? diag duplicate-case-label dup
//? diag exact
