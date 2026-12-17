import java.util.List;
import java.time.Duration;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.TimeUnit;
import java.util.function.Function;

class Main {
    void f(List<String> names) {
        List<String> a = new /*@n1*/;
        Map<String, Integer> m = new /*@n2*/;
        Runnable r = /*@lam*/;
        Function<String, Integer> fn = /*@lam2*/;
        TimeUnit unit = /*@en*/;
        names.stream().map(/*@arg*/);
        sleep(/*@en2*/);
        Shape s = new /*@impl*/;
        Duration d = /*@dur*/;
        Optional<String> o = /*@opt*/;
        Duration d2 = ofS/*@dur_prefix*/;
    }

    void sleep(TimeUnit u) {}
}

interface Shape {}

class Circle implements Shape {}
//? complete n1 first ArrayList
//? insert n1 ArrayList ~ "ArrayList<>(" snippet
//? complete n1 order ArrayList LinkedList List
//? complete n2 first HashMap
//? complete lam first "() -> {}"
//? complete lam2 first "s -> "
//? insert lam2 "s -> " ~ "s -> $0" snippet
//? complete en order TimeUnit.SECONDS names
//? complete en lacks unit
//? complete arg first "s -> "
//? complete en2 has TimeUnit.DAYS
//? complete impl first Circle
//? complete dur has Duration.ZERO Duration.ofSeconds(…) Duration.ofMillis(…)
//? complete dur order Duration.ZERO Duration.ofSeconds(…)
//? insert dur Duration.ofSeconds(…) ~ "Duration.ofSeconds($0)" snippet
//? complete opt has Optional.empty(…) Optional.of(…)
//? complete dur_prefix first Duration.ofSeconds(…)
//? complete dur_prefix lacks Duration.ofMillis(…)
