import java.io.IOException;
import java.util.concurrent.Callable;

class Main {
    interface Startable extends AutoCloseable {
        @Override default void /*@startable_close*/close() {}
    }
    interface Channel extends AutoCloseable {
        /** Closes the channel. */
        @Override void /*@channel_close*/close() throws IOException;
    }

    // The overridden AutoCloseable.close() is not inherited, wherever it is listed.
    static class Container implements AutoCloseable, Startable {}
    static class Reversed implements Startable, AutoCloseable {}
    static class Special extends Container {}
    static abstract class Pipe implements AutoCloseable, Channel {}

    interface Source<T> { T read(T seed) throws Exception; }
    interface Text extends Source<String> { @Override String read(String seed); }
    interface Loud extends Text { @Override String /*@loud_read*/read(String seed); }
    static abstract class Reader implements Source<String>, Text, Loud {}

    void resource() {
        try (Container a = new Container(); Reversed b = new Reversed(); Special c = new Special()) {
        }
    }

    void calls(Container a, Special b, Reader r) {
        a./*@call_close*/close();
        b.close();
        r./*@call_read*/read("x");
        Runnable close = a::close;
    }

    void stillReported(Pipe p, Callable<String> c) {
        p./*@pipe_close*/close();
        try (/*@pipe_resource*/Pipe q = p) {
        }
        c./*@callable*/call();
    }

    // Same parameters once `T` is `String`, but an overload, not an override.
    interface Sink<T> { void /*@sink_put*/put(T value); }
    interface Hidden<T> extends Sink<T> { private void put(String value) throws Exception {} }
    interface Many { void all(String... values); }
    interface Fixed extends Many { void all(String[] values); }
    static abstract class Notes implements Sink<String>, Hidden<String>, Many, Fixed {}

    void overloads(Notes n) {
        n./*@call_put*/put("x");
        n.all("x", "y");
    }

    // Parameter types that do not resolve do not prove an override either.
    static class Parts { static class Head {} static class Tail {} }
    interface First<T extends Parts> { String part(T.Head head); }
    interface Second<T extends Parts> extends First<T> { int part(T.Tail tail) throws Exception; }
    static abstract class Both implements First<Parts>, Second<Parts> {}

    String unresolved(Both both, Parts.Head head) {
        return both.part(head).trim();
    }

    void handled(Pipe p) {
        try {
            p.close();
        } catch (IOException e) {
        }
        try (Pipe q = p) {
        } catch (IOException e) {
        }
    }
}
//? def call_close -> startable_close
//? def call_read -> loud_read
//? def call_put -> sink_put
//? def pipe_close -> channel_close
//? hover pipe_close ~ "Closes the channel."
//? hover call_close !~ "Exception"
//? diag unhandled-exception pipe_close
//? diag unhandled-exception pipe_resource
//? diag unhandled-exception callable
//? diag exact
