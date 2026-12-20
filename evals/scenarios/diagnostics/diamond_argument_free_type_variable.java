// A diamond constructor call is a poly expression: as an argument of a generic method it
// constrains the method's type variable like any other argument. With no other constraint on
// that variable, the diamond's own type decides it. javac accepts the first six calls and
// rejects the last one, whose target type the inferred type does not satisfy.
import java.util.ArrayList;
import java.util.List;

class Adapter<E> implements Iterable<E> {
    private final Iterable<E> source;

    Adapter(Iterable<E> source) {
        this.source = source;
    }

    @Override
    public java.util.Iterator<E> iterator() {
        return this.source.iterator();
    }
}

class Use {
    static <T> T first(Iterable<T> it) {
        return null;
    }

    void f() {
        List<Boolean> list = new ArrayList<>();
        Object a = first(new Adapter<>(list));
        Object b = first(new Adapter<>(List.of(1)));
        Iterable<CharSequence> chars = new Adapter<>(List.of("x"));
        Object c = first(new Adapter<>(chars));
        Object d = first(new ArrayList<>(list));
        Adapter<Boolean> typed = new Adapter<>(list);
        Object e = first(typed);

        String bad = first(new Adapter<>(/*@bad*/list));
    }
}
//? diag type-mismatch bad
//? diag exact
