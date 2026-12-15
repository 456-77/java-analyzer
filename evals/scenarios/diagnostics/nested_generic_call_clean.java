import java.util.List;
import java.util.Map;

class Main {
    record Pair(List<List<Object>> left, List<List<Object>> right) {}

    static Pair pair(List<List<Object>> left, List<List<Object>> right) {
        return new Pair(left, right);
    }

    static void take(Map<String, List<Object>> m) {}

    void run() {
        Pair a = pair(List.of(List.of("a", 1, 2)), List.of());
        Pair b = pair(List.of(), List.of(List.of("b")));
        List<List<Object>> c = List.of(List.of("c"), List.of(1, 2));
        List<List<List<Object>>> d = List.of(List.of(List.of("d")));
        take(Map.of("k", List.of("v")));
        System.out.println(a + " " + b + " " + c + " " + d);
    }
}
//? diag none
