//- /lombok/Getter.java
package lombok;
public @interface Getter {}
//- /lombok/Value.java
package lombok;
public @interface Value {}
//- /lombok/NoArgsConstructor.java
package lombok;
public @interface NoArgsConstructor { AccessLevel access() default AccessLevel.PUBLIC; }
//- /lombok/AccessLevel.java
package lombok;
public enum AccessLevel { PUBLIC, PRIVATE }
//- /other/Getter.java
package other;
public @interface Getter {}
//- /other/NoArgsConstructor.java
package other;
public @interface NoArgsConstructor {}
//- /app/Value.java
package app;
@interface Value {}
//- /app/Plain.java
package app;
@Value
class Plain {
    int count;
}
//- /app/Imported.java
package app;
import lombok.*;
import other.NoArgsConstructor;
@NoArgsConstructor
class Imported {
    final int id;
    Imported(int id) { this.id = id; }
}
//- /app/Declared.java
package app;
import lombok.*;
class Declared {
    @interface Value {}
    @Value
    static class Row { int x; }
    void write(Row row) { row.x = 1; }
}
//- /app/Elsewhere.java
package app;
import other.*;
@Getter
class Elsewhere { int x; }
//- /app/Real.java
package app;
import lombok.*;
@Value
class Real { int x; }
//- /app/Main.java
package app;
class Main {
    Runnable cast(Plain plain) {
        plain.count = 1;
        return (Runnable) plain;
    }
    void create() {
        new Imported(1);
        new /*@ctor*/Imported();
    }
    int read(Elsewhere row, Real real) {
        return real.getX() + row./*@elsewhere*/getX();
    }
}
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    @interface Default {}
}
//- /app/Marks.java
package app;
interface Marks {
    @interface Default {}
}
//- /other/Value.java
package other;
public @interface Value {}
//- /app/Late.java
package app;
import lombok.*;
@other.Value
class Far {
    int count;
    void set() { count = 1; }
}
class Late {
    int block() {
        class Row { @Getter int x; }
        int x = new Row().getX();
        class Getter {}
        return x;
    }
    void beside() {
        class Builder implements Marks {}
        class Rows {
            @lombok.Builder static class Row { @Builder.Default final int /*@x_decl*/x = 1; }
            Object row = Row.builder()./*@x*/x(2);
        }
    }
    int group(int kind) {
        switch (kind) {
            default:
                class Row { @Getter int x; }
                int x = new Row().getX();
                class Getter {}
                return x;
        }
    }
}
//? def x -> x_decl
//? diag argument-mismatch ctor
//? diag unresolved-method elsewhere
//? diag exact
