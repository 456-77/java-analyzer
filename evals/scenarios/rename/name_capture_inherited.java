interface Limits { int max = 1; }

class Base {
    int /*@count*/count;
    static int /*@total*/total;
}

class Both extends Base implements Limits { int f() { return max; } }

class Blocking extends Base { private int hidden; }

class Below extends Blocking {
    int f() { return count; }
    int g() { return total; }
}

class Box<T> {
    int size;
    int get() { return 0; }
}

class Main {
    int /*@own*/own;
    static final int /*@blank*/blank;
    static { int n = 1; blank = n; }
    Object any = "";
    boolean flag = any instanceof Integer k && k > 0;
    int label(int x) { return own + x; }

    Box<String> diamond() {
        return new Box<>() { int get() { return own; } };
    }
}

class Secret extends Base { private int /*@secret*/secret; int f() { return count; } }

class BelowSecret extends Secret { int f() { return count; } }
//? rename count max ; has "class Both extends Base implements Limits { int f() { return Limits.max; } }"
//? rename count hidden ; fails
//? rename total hidden ; has "int g() { return Base.hidden; }"
//? rename own size ; has "return Main.this.size;"
//? rename own k ; has "return k + x;"
//? rename blank n ; fails
//? rename secret count ; fails
