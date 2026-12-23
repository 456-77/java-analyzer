//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/Generated.java
package lombok;
public @interface Generated {}
//- /lombok/experimental/SuperBuilder.java
package lombok.experimental;
public @interface SuperBuilder {}
//- /app/Built.java
package app;
@lombok.experimental.SuperBuilder
class Built {
    int x;
    // Lombok generates its only subclass
    @lombok.Generated
    public static abstract sealed class BuiltBuilder<C extends Built, B extends BuiltBuilder<C, B>> {}
}
//- /app/Shape.java
package app;
@lombok.Getter
abstract sealed class Shape permits Circle, Square, Point {
    private int id;
}
//- /app/Circle.java
package app;
@lombok.Getter
class /*@sealed*/Circle extends Shape {}
//- /app/Square.java
package app;
class /*@plain*/Square extends Shape {}
//- /app/Point.java
package app;
@lombok.Value
class Point extends Shape {}
//- /app/Named.java
package app;
sealed interface Named permits Person, Company {}
//- /app/Person.java
package app;
@lombok.Getter
class /*@named*/Person implements Named {}
//- /app/Company.java
package app;
@lombok.Getter
non-sealed class Company implements Named {}
//- /app/Loose.java
package app;
@lombok.Getter
/*@non*/non-sealed class Loose {}
//? diag sealed-subtype sealed
//? diag sealed-subtype plain
//? diag sealed-subtype named
//? diag sealed-subtype non
//? diag exact
