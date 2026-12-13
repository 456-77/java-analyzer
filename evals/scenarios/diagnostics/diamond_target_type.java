// #580：菱形构造作泛型方法实参时，它的类型实参要和调用的目标类型一起推断。
// 前五个 javac 接受；后三个目标类型和构造器实参冲突，javac 拒绝。
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.Optional;

class Box<U> {
    Box(U u) {}
}

class Use {
    void f() {
        List<Box<Number>> a = List.of(new Box<>(1));
        Map<String, Box<Number>> b = Map.of("k", new Box<>(1));
        Optional<Box<Number>> c = Optional.of(new Box<>(1));
        List<Box<Number>> d = Arrays.asList(new Box<>(1));
        List<Box<Box<Number>>> nested = List.of(new Box<>(new Box<>(1)));
        take(List.of(new Box<>(1)));
        takeBox(new Box<>(1));

        List<Box<String>> bad = List.of(new Box<>(/*@bad*/1));
        Map<String, Box<String>> badMap = Map.of("k", new Box<>(/*@badMap*/1));
        takeBad(List.of(new Box<>(/*@badTake*/"x")));
    }

    void take(List<Box<Number>> l) {}
    void takeBox(Box<Number> b) {}
    void takeBad(List<Box<Number>> l) {}
}
//? diag type-mismatch bad
//? diag type-mismatch badMap
//? diag type-mismatch badTake
//? diag exact
