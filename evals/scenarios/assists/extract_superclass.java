//- /app/Child.java
package app;

public class /*@child*/Child {
    public int common() {
        return 42;
    }

    public int specific() {
        return common();
    }

    public int own() {
        return 7;
    }
}

//? extract_superclass child Parent "common() : int" "abstract:specific() : int" ; has "class Child extends Parent" ; has "//- Parent.java" ; has "abstract class Parent" ; has "int specific();" ; has "return common();" ; lacks "class Child extends Parent {\n    public int common()"
