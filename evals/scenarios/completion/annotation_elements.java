//- /org/tx/Transactional.java lib:tx
package org.tx;

public @interface Transactional {
    String value() default "";
    Propagation propagation() default Propagation.REQUIRED;
    boolean readOnly() default false;
    Class<? extends Throwable>[] rollbackFor() default {};
    int timeout() default -1;
}
//- /org/tx/Propagation.java lib:tx
package org.tx;

public enum Propagation { REQUIRED, REQUIRES_NEW, NEVER }
//- /org/tx/Timed.java lib:tx
package org.tx;

public @interface Timed {
    long millis();
    String name() default "";
}
//- /app/Service.java
package app;

import java.lang.annotation.Retention;
import java.util.List;

import org.tx.Propagation;
import org.tx.Timed;
import org.tx.Transactional;

public class Service {
    List<String> list() { return null; }

    @Transactional(/*@first_arg*/)
    public void save() {}

    @Transactional(roll/*@prefix*/)
    public void update() {}

    @Transactional(readOnly = true, /*@second_arg*/)
    public void find() {}

    @Timed(/*@no_value*/)
    public void timed() {}

    @Transactional(propagation = /*@enum_value*/)
    public void nested() {}

    @Retention(/*@value_shorthand*/)
    @interface Marker {}

    @Transactional(/*@unclosed*/
    public void remove() {}
}
//? complete first_arg has value readOnly rollbackFor timeout
//? complete first_arg order rollbackFor String
//? complete first_arg lacks list
//? complete prefix first rollbackFor
//? complete second_arg has rollbackFor timeout
//? complete second_arg lacks readOnly list
//? complete no_value has millis name
//? complete no_value lacks list
//? complete enum_value has Propagation.REQUIRED Propagation.REQUIRES_NEW Propagation.NEVER
//? complete enum_value order Propagation.NEVER String
//? complete enum_value lacks list
//? complete value_shorthand first value
//? complete value_shorthand has RetentionPolicy.RUNTIME
//? complete value_shorthand lacks list
//? complete unclosed has readOnly rollbackFor
//? complete unclosed order rollbackFor String
//? complete unclosed lacks list
