import java.util.function.IntUnaryOperator;

class Base {
    int inherited;
    static int shared;
}

class Main extends Base {
    private int /*@count*/count;
    static int /*@total*/total;
    final int /*@limit*/limit = 1;
    int size;

    Main(int n) { count = n; }

    int parameter(int /*@param*/value) { return size + value; }

    int block(int a) {
        int r = size;
        { int /*@block*/inner = a; r += inner + size; }
        return r + size;
    }

    IntUnaryOperator lambda = n -> n * count;

    int pattern(Object o) { return o instanceof Integer n && n > count ? n : 0; }

    static int statics(int n) { return total + n; }

    int label(int k) {
        switch (k) {
            case limit: return 1;
            default: return 0;
        }
    }

    int label(int k, int cap) { return limit + cap; }

    int own() { return count + inherited + shared; }

    class Inner {
        int /*@field*/field;
        int width;
        int use() { return count + width + size + field; }
    }

    Object anonymous(int seen) {
        return new Object() {
            int /*@anon*/hits;
            int use() { return hits + seen; }
        };
    }
}
//? rename count n ; has "this.n = n;" ; has "n -> n * this.n;" ; has "n > this.n ? n : 0" ; has "return n + inherited + shared;" ; lacks "count"
//? rename count width ; has "return Main.this.width + width + size + field;" ; has "width = n;"
//? rename count inherited ; has "return inherited + super.inherited + shared;"
//? rename count shared ; has "return shared + inherited + Base.shared;"
//? rename total n ; has "return Main.n + n;"
//? rename limit k ; fails
//? rename limit cap ; has "case cap:" ; has "return this.cap + cap;"
//? rename param size ; has "int parameter(int size) { return this.size + size; }"
//? rename param total ; has "int parameter(int total) { return size + total; }"
//? rename block size ; has "int r = size;" ; has "{ int size = a; r += size + this.size; }" ; has "return r + size;"
//? rename field size ; has "return count + width + Main.this.size + size;"
//? rename anon seen ; fails
