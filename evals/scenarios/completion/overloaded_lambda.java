import java.util.function.Consumer;

class Main {
    void run(int id, Consumer<String> c) {}
    void run(String name, Runnable r) {}

    void f() {
        Thread t = new Thread(/*@thread*/);
        run("a", /*@second*/);
        run(/*@first*/);
    }
}
//? complete thread has "() -> {}"
//? complete second has "() -> {}"
//? complete second lacks "s -> "
//? complete first lacks "() -> {}" "s -> "
