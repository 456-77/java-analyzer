// #580：合法写法的对照：菱形实参从外层调用的目标类型得到类型实参，javac 和 analyzer
// 都不该报错。
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.Optional;

class BoxClean<U> {
    BoxClean(U u) {}
}

class UseClean {
    void f() {
        List<BoxClean<Number>> a = List.of(new BoxClean<>(1));
        Map<String, BoxClean<Number>> b = Map.of("k", new BoxClean<>(1));
        Optional<BoxClean<Number>> c = Optional.of(new BoxClean<>(1));
        List<BoxClean<Number>> d = Arrays.asList(new BoxClean<>(1));
        List<BoxClean<BoxClean<Number>>> nested = List.of(new BoxClean<>(new BoxClean<>(1)));
        BoxClean<BoxClean<Number>> nestedPlain = new BoxClean<>(new BoxClean<>(1));
        List<BoxClean<Number>> plain = new java.util.ArrayList<>();
        BoxClean<Number> plainBox = new BoxClean<>(1);
        take(List.of(new BoxClean<>(1)));
        takeBox(new BoxClean<>(1));
    }

    void take(List<BoxClean<Number>> l) {}
    void takeBox(BoxClean<Number> b) {}
}
//? diag none
