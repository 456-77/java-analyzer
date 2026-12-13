// #581 的干净伴生场景：继承来的内部类用菱形创建，各种写法都不该报诊断。
import java.util.List;

class Base581<T> {
    class Inner<U> {
        Inner(U u) {}
        T get() { return null; }
        U own() { return null; }
    }
}
class Sub581 extends Base581<String> {}
class Mid581 extends Sub581 {}
class GenSub581<V> extends Base581<List<V>> {}

class Use581 extends Mid581 {
    void f() {
        String a = new Inner<>(1).get();
        Integer b = new Inner<>(1).own();
        String c = new Inner<Integer>(1).get();
        String d = this.new Inner<>(1).get();
        String e = new Sub581().new Inner<>(1).get();
        String f = new Mid581().new Inner<>(1).get();
        List<Integer> g = new GenSub581<Integer>().new Inner<>(1).get();
        String h = new Base581<String>.Inner<>(1).get();
        String i = new Inner<>(1) {}.get();
        String j = new Sub581.Inner<>(1).get();
        List<Integer> k = new GenSub581<Integer>.Inner<>(1).get();
        List<Base581<String>.Inner<Integer>> list = List.of(new Inner<>(1));
        String elem = list.get(0).get();
        a.length();
    }
}

class GenUse581<V> extends Base581<V> {
    V v = new Inner<>(1).get();
}
class InBase581<T> {
    T t = new Inner<>(1).get();
    class Inner<U> { Inner(U u) {} T get() { return null; } }
}
//? diag none
