//- /p/Flags.java
package p;
public class Flags {
    public boolean /*@finite*/less(double d, Float f, int i) {
        return d < f;
    }
    public boolean /*@integral*/ordered(int x, Long y) {
        return x < y;
    }
    boolean /*@unsupported*/ready;
    void update(boolean value) { ready &= value; }
}
//- /p/Main.java
package p;
class Main {
    boolean check(Flags flags) { return flags.less(Double.NaN, 0.0f, 1); }
}

//? invert_boolean finite notLess ; has "return !(d < f);" ; has "return !flags.notLess(Double.NaN, 0.0f, 1);" ; lacks "return d >= f;"
//? invert_boolean integral unordered ; has "return x >= y;"
//? invert_boolean unsupported notReady ; fails
