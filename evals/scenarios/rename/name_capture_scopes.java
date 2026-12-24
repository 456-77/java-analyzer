class Main {
    int /*@field*/field;
    final int /*@label*/label = 1;
    static final int blank;

    static {
        Object any = 1;
        if (any instanceof Integer /*@pattern*/pattern) { System.out.println(pattern); }
        blank = 1;
    }

    int positive(Object o) {
        if (o instanceof Integer n) return n;
        return field;
    }

    int negated(Object o) {
        if (!(o instanceof Integer n)) return 0;
        return field + n;
    }

    int loop(Object o) {
        while (!(o instanceof Integer n)) { o = 1; }
        return field - n;
    }

    int branches(Object o) {
        switch (o) {
            case Integer n: return field * n;
            default: return field;
        }
    }

    int resource() throws Exception {
        try (var n = new java.io.StringReader("")) { return n.read(); } finally { field = 1; }
    }

    int constant(Object o, int k) {
        if (o instanceof String n) return n.length();
        if (o instanceof Integer n) { return n; } else { k++; }
        switch (k) { case label: return 1; default: return 0; }
    }
}

class Box<T> {
    private int /*@size*/size = 2;
    int get() { return size; }
    Box<T> outerLocal(int n) { return new Box<>() { int get() { return n; } }; }
    Box<T> innerLocal() { return new Box<>() { int get() { int n = 3; return size * n; } }; }
}

class Parent<T> {
    int /*@parent*/parent;
    int value;
    int f() { return 0; }
    Parent<T> hiding() { return new Parent<>() { int /*@child*/child; int f() { return child + value; } }; }
    Parent<T> hidden() { return new Parent<>() { int own; int f() { return own + parent; } }; }
}

class Anonymous {
    int run() {
        return new Object() {
            static final int /*@constant*/constant = 2;
            int f(int n) { return constant + n; }
        }.f(1);
    }
}

interface Shape { int /*@sides*/SIDES = 4; }

record Square(int side) implements Shape { Square { if (side < 0) throw new RuntimeException(); } }
//? rename pattern blank ; has "blank) { System.out.println(blank); }" ; has "blank = 1;"
//? rename field n ; has "return this.n + n;" ; has "return this.n - n;" ; has "return this.n * n;" ; has "default: return n;" ; has "finally { n = 1; }"
//? rename label n ; has "case n: return 1;"
//? rename size n ; has "{ int get() { return n; } }" ; has "return Box.this.n * n;"
//? rename constant n ; fails
//? rename constant m ; has "return m + n;"
//? rename sides side ; has "int side = 4;" ; has "if (side < 0)"
//? rename child value ; has "return value + super.value;"
//? rename parent own ; has "return own + super.own;"
