import java.io.Serializable;
import java.util.List;

class Main {
    static class Message implements Serializable {}

    static class Text extends Message {}

    static abstract class Listener<T extends Message> {
        Listener() {}

        Listener(T first) {}

        abstract void on(T message);
    }

    static abstract class Named<T extends Message> {
        Named(String name, List<String> aliases) {}

        abstract void on(T message);
    }

    // `?` adds nothing to the declared bound: T is Message, not Object (JLS 18.4).
    Listener<?> unbounded = /*@unbounded*/new Listener<>() { void on(Message m) {} };
    Listener<? extends Serializable> wider = /*@wider*/new Listener<>() { void on(Message m) {} };
    Listener<? extends Text> narrower = /*@narrower*/new Listener<>() { void on(Text m) {} };
    Listener<? super Text> lower = new Listener<>() { void on(Text m) {} };
    Listener<?> argument = new Listener<>(new Text()) { void on(Text m) {} };
    Named<?> named = /*@named*/new Named<>("a", List.of()) { void on(Message m) {} };

    Listener<?> wrong = new /*@wrong*/Listener<>() { void on(Text m) {} };
    Listener<?> missing = new /*@missing*/Listener<>() {};
}
//? hover unbounded ~ "Listener<Main.Message>"
//? hover wider ~ "Listener<Main.Message>"
//? hover narrower ~ "Listener<Main.Text>"
//? hover named ~ "Named<Main.Message>"
//? diag missing-implementation wrong
//? diag missing-implementation missing
//? diag exact
