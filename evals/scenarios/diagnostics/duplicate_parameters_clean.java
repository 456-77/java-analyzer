// 和形参同名、但 javac 接受的声明：字段、方法、类型参数、别的方法的形参、局部类方法的形参、
// 接收者参数和记录的规范构造器。
class Params {
    int a;

    void a() {
    }

    <T> void typed(T T) {
    }

    void one(int a) {
    }

    void two(int a, int b) {
        class Local {
            void inner(int a, int b) {
            }
        }
        new Local().inner(a, b);
    }

    class Inner {
        Inner(Params Params.this, int Params) {
        }
    }
}

record Pair(int a, int b) {
    Pair(int a, int b) {
        this.a = a;
        this.b = b;
    }
}
//? diag none
