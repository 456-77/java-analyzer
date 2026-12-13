// issue #597：记录和 sealed 层次都在依赖库里（class 文件）时，嵌套记录模式的并集也算穷尽。
//? level 21
//- /lib/api/Shape.java lib:api
package api;

public sealed interface Shape permits Circle, Square {
    double area();
}
//- /lib/api/Circle.java lib:api
package api;

public final class Circle implements Shape {
    public double area() { return 1; }
}
//- /lib/api/Square.java lib:api
package api;

public final class Square implements Shape {
    public double area() { return 2; }
}
//- /lib/api/Card.java lib:api
package api;

public record Card(Shape shape) { }
//- /src/app/Main.java
package app;

import api.Card;
import api.Circle;
import api.Square;

public class Main {
    static double single(Card c) {
        return switch (c) {
            case Card(Circle ci) -> ci.area();
            case Card(Square sq) -> sq.area();
        };
    }
}
//? diag none
