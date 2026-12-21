// 方法和构造器的形参重名：javac 报 already.defined，没有方法体的方法也报。
abstract class Main {
    void method(int a, String /*@method*/a) {
    }

    Main(int a, int b, long /*@constructor*/a) {
    }

    abstract void abstractMethod(int a, int... /*@varargs*/a);

    void large() {
        System.out.println("padding line 0 so this body is analysed on its own cached tree");
        System.out.println("padding line 1 so this body is analysed on its own cached tree");
        System.out.println("padding line 2 so this body is analysed on its own cached tree");
        System.out.println("padding line 3 so this body is analysed on its own cached tree");
        System.out.println("padding line 4 so this body is analysed on its own cached tree");
        System.out.println("padding line 5 so this body is analysed on its own cached tree");
        System.out.println("padding line 6 so this body is analysed on its own cached tree");
        System.out.println("padding line 7 so this body is analysed on its own cached tree");
        class Local {
            void f(int x, int /*@local*/x) {
            }
        }
        new Local().f(1, 2);
    }
}

interface Api {
    void call(Object o, Object /*@interface*/o);
}
//? diag duplicate-variable method
//? diag duplicate-variable constructor
//? diag duplicate-variable varargs
//? diag duplicate-variable local
//? diag duplicate-variable interface
//? diag exact
