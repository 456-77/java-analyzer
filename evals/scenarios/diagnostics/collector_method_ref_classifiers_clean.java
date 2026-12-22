// javac comparison (#696 family): collector arguments with a method-reference classifier
// are inferred together with collect; the element type comes from the target type's
// `? super T` position (javac 21 accepts, no warnings).
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;

class Main {
    Map<String, List<Integer>> oneArg(List<Integer> xs) {
        return xs.stream().collect(Collectors.groupingBy(Object::toString));
    }

    Map<String, List<Integer>> withDownstream(List<Integer> xs) {
        return xs.stream().collect(Collectors.groupingBy(Object::toString, Collectors.toList()));
    }

    Map<Integer, List<Integer>> nestedResult(List<Integer> xs) {
        return xs.stream().collect(Collectors.groupingBy(Object::hashCode, Collectors.toList()));
    }

    void run(List<Integer> xs) {
        System.out.println(oneArg(xs) + " " + withDownstream(xs) + " " + nestedResult(xs));
    }
}
//? diag none
