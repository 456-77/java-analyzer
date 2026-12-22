// javac comparison: with a downstream collector whose D is String the result really is
// Map<String, String>, so the Map<String, List<String>> target must still be an error
// (javac 21: incompatible types).
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;

class Main {
    Map<String, List<String>> bad(List<Integer> xs) {
        return /*@joining_downstream*/xs.stream()
                .collect(Collectors.groupingBy(Object::toString, Collectors.joining(",")));
    }
}
//? diag type-mismatch joining_downstream
//? diag exact
