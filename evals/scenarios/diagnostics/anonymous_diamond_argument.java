import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

class Sessions {
    static final int MAX = 100;

    private final Map<String, List<Integer>> field = Collections.synchronizedMap(
            new LinkedHashMap<>(16, 0.75f, true) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<String, List<Integer>> eldest) {
                    return size() > MAX;
                }
            });

    Map<String, List<Integer>> returned() {
        return Collections.synchronizedMap(/*@map*/new LinkedHashMap<>() {
            @Override
            protected boolean removeEldestEntry(Map.Entry<String, List<Integer>> eldest) {
                return size() > MAX && eldest.getValue().isEmpty();
            }
        });
    }

    Collection<String> widened() {
        return Collections.unmodifiableCollection(new ArrayList<>() {
            @Override
            public boolean add(String value) {
                return !value.isEmpty() && super.add(value);
            }
        });
    }

    static <T> Source<T> wrap(Source<T> source) {
        return source;
    }

    Source<String> tagged() {
        return wrap(new Tagged<>() {
            @Override
            void accept(String value) { }
        });
    }

    Source<String> extraParameter() {
        return wrap(new Keyed<>() {
            @Override
            void accept(String value) { }
        });
    }

    Source<String> missing() {
        return wrap(new /*@missing*/Tagged<>() { });
    }

    Source<String> wrongType() {
        return wrap(new /*@wrong*/Tagged<>() {
            @/*@override*/Override
            void accept(Integer value) { }
        });
    }
}

interface Source<T> { }

abstract class Tagged<T> implements Source<T> {
    abstract void accept(T value);
}

abstract class Keyed<K, T> implements Source<T> {
    K key;

    abstract void accept(T value);
}
//? diag missing-implementation missing
//? diag missing-implementation wrong
//? diag invalid-override override
//? diag exact
