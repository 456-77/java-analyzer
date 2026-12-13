//- /kotlin/Tool.java libdir:kotlin
package kotlin;

/** Stands in for a class compiled from Kotlin into a class-file directory. */
public class Tool {
    public static int answer() {
        return 42;
    }
}

//- /app/Main.java
package app;

import kotlin.Tool;

class Main {
    int read() {
        return Tool./*@use*/answer();
    }
}
//? def use -> lib kotlin.Tool#answer ~ "answer()"
//? hover use ~ "int answer()"
//? diag none
