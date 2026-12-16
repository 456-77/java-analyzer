//- /app/src/main/java/module-info.java module:app
module m.app {
    requires m./*@ws*/core;
    requires /*@ws_qualifier*/m.core;
    requires java./*@jdk*/logging;
    requires lib./*@lib*/named;
    requires /*@auto*/lib;
    requires m./*@unknown*/missing;
    exports app./*@pkg*/api to m./*@exp*/core;
    opens app.api to m./*@opens*/core;
}
//- /app/src/main/java/app/api/A.java module:app
package app.api;
public class A {}
//- /core/src/main/java/module-info.java module:core
/** The core module. */
open module m./*@decl*/core {
    exports core.api;
}
//- /core/src/main/java/core/api/Api.java module:core
package core.api;
public class Api {}
//- /module-info.java lib:named
module lib.named { exports lib.p; }
//- /lib/p/P.java lib:named
package lib.p;
public class P {}
//- /auto/q/Q.java lib:plain
package auto.q;
public class Q {}
//? module app core lib:named lib:plain
//? module core
//? def ws -> decl
//? def ws_qualifier -> decl
//? def exp -> decl
//? def opens -> decl
//? def decl -> decl
//? def jdk -> module java.logging
//? def lib -> module lib.named
//? def auto -> module lib
//? def unknown -> none
//? def pkg -> none
//? hover ws ~ "open module m.core"
//? hover ws ~ "The core module."
//? hover exp ~ "exports core.api;"
//? hover jdk ~ "module java.logging"
//? hover jdk ~ "exports java.util.logging;"
//? hover lib ~ "exports lib.p;"
//? hover auto ~ "lib.jar"
