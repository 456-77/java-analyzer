import java.util.List;
import java.util.function.BinaryOperator;

record Point(int x, int y) {
}

@interface Range {
    int from() default 0;

    int[] steps() default {};
}

enum Level {
    LOW(1), HIGH(2, /*@enumConstant*/);

    Level(int weight) {
    }
}

enum Plain {
    FIRST, SECOND,
}

class Main {
    Main(int a) {
    }

    Main() {
        this(1, /*@explicitConstructor*/);
    }

    @Range(from = 1, /*@annotation*/)
    int[] legalArray = {1, 2, };

    @Range(steps = {1, 2, })
    int[] legalCreation = new int[] {1, 2, };

    List<String, /*@typeArgument*/> names;

    static int sum(int a, int b) {
        return a + b;
    }

    void calls(Object o) {
        sum(1, 2, /*@methodCall*/);
        new Point(1, 2, /*@creation*/);
        // with a line break the error is at the end of the line, like a missing semicolon
        sum(1, 2,/*@nextLine*/
        );
        BinaryOperator<Integer> implicit = (a, b, /*@implicitLambda*/) -> a;
        BinaryOperator<Integer> explicit = (Integer a, Integer b, /*@explicitLambda*/) -> a;
        if (o instanceof Point(int x, int y, /*@recordPattern*/)) {
            System.out.println(x + y);
        }
    }

    <T, /*@typeParameter*/> void generic(T t) {
    }
}
//? diag syntax-error enumConstant
//? diag syntax-error explicitConstructor
//? diag syntax-error annotation
//? diag syntax-error typeArgument
//? diag syntax-error methodCall
//? diag syntax-error creation
//? diag syntax-error nextLine
//? diag syntax-error implicitLambda
//? diag syntax-error explicitLambda
//? diag syntax-error recordPattern
//? diag syntax-error typeParameter
//? diag exact
