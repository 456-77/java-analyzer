//- /lib/Helper.java
package lib;

public class Helper {
    public static int helperValue() { return 1; }
    public static final int HELPER_LIMIT = 3;
    private static int helperSecret() { return 1; }
    public int helperInstance() { return 1; }
}
//- /app/Main.java
package app;

import java.util.List;

class Main {
    void a(List<String> names) {
        names.stream().collect(toLi/*@collect*/);
        var x = helperVal/*@helper*/;
        var y = HELPER_/*@constant*/;
        var z = ma/*@short*/;
        var w = helperSec/*@private*/;
    }
}
//? complete collect has toList toUnmodifiableList
//? insert collect toList ~ "toList()"
//? complete helper has helperValue
//? complete helper lacks helperInstance
//? complete constant has HELPER_LIMIT
//? complete private lacks helperSecret
//? complete short lacks Collectors
