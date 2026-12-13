// #581：继承来的泛型内部类用菱形创建时，外层的类型实参要按使用处的父类代换。
// own 的实参由构造器实参推出，外层的实参来自把使用处看成声明它的类。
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
        var /*@diamond*/a = new Inner<>(1).get();
        var /*@own*/b = new Inner<>(1).own();
        var /*@explicitOwn*/c = new Inner<Integer>(1).get();
        var /*@this*/d = this.new Inner<>(1).get();
        var /*@qualified*/e = new Sub581().new Inner<>(1).get();
        var /*@deeper*/f = new Mid581().new Inner<>(1).get();
        var /*@generic*/g = new GenSub581<Integer>().new Inner<>(1).get();
        var /*@explicitOuter*/h = new Base581<String>.Inner<>(1).get();
        var /*@anonymous*/i = new Inner<>(1) {}.get();
        var /*@subName*/j = new Sub581.Inner<>(1).get();
        var /*@genericName*/k = new GenSub581<Integer>.Inner<>(1).get();
        var /*@arg*/list = List.of(new Inner<>(1));
        var /*@elem*/elem = list.get(0).get();
        a./*@length*/length();
    }
}

// 外层还是类型变量时照原样留着，不能换成别的东西
class GenUse581<V> extends Base581<V> {
    V /*@typeVar*/v = new Inner<>(1).get();
}
class InBase581<T> {
    T /*@inBase*/t = new Inner<>(1).get();
    class Inner<U> { Inner(U u) {} T get() { return null; } }
}
//? hover diamond ~ "String a"
//? hover own ~ "Integer b"
//? hover explicitOwn ~ "String c"
//? hover this ~ "String d"
//? hover qualified ~ "String e"
//? hover deeper ~ "String f"
//? hover generic ~ "List<Integer> g"
//? hover explicitOuter ~ "String h"
//? hover anonymous ~ "String i"
//? hover subName ~ "String j"
//? hover genericName ~ "List<Integer> k"
//? hover arg ~ "List<Base581<String>.Inner<Integer>> list"
//? hover elem ~ "String elem"
//? hover typeVar ~ "V v"
//? hover inBase ~ "T t"
//? def length -> lib java.lang.String#length
//? diag none
