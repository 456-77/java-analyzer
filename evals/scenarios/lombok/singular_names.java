//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/Singular.java
package lombok;
public @interface Singular { String value() default ""; }
//- /app/Service.java
package app;

import java.util.List;
import java.util.Map;
import lombok.Builder;
import lombok.Singular;

@Builder
public class Service {
    @Singular
    private final List<String> /*@statuses*/statuses;
    @Singular
    private final List<String> hostAliases;
    @Singular
    private final List<String> movies;
    @Singular
    private final Map<String, String> databases;
    @Singular
    private final List<String> /*@leaves*/leaves;
}
//- /app/Main.java
package app;

class Main {
    Service run() {
        return Service.builder()
                ./*@status*/status("up")
                .hostAlias("db")
                .movie("m")
                .database("main", "url")
                ./*@leaf*/leaf("l")
                ./*@build*/build();
    }

    void complete(Service.ServiceBuilder builder) {
        builder./*@members*/hashCode();
    }
}
//? diag none
//? def status -> statuses
//? def leaf -> leaves
//? hover build ~ "Service build()"
//? complete members has status hostAlias movie database leaf statuses clearStatuses
//? complete members lacks statuse hostAliase movy databasis leave
