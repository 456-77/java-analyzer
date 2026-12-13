//- /lib/Service.java lib:api open
package lib;

public interface Service {
    String /*@service*/run();
}
//- /lib/BaseService.java lib:api
package lib;

public abstract class BaseService implements Service {
}
//- /app/Direct.java
package app;

import lib.Service;

public class Direct implements Service {
    @Override
    public String /*@direct*/run() { return "direct"; }
}
//- /app/Worker.java
package app;

import lib.BaseService;

public class Worker extends BaseService {
    @Override
    public String /*@worker*/run() { return "worker"; }
}
//- /app/Main.java
package app;

import lib.Service;

class Main {
    String go(Service /*@svc*/s) { return s./*@call*/run(); }
}
//? impl service -> direct worker
//? impl call -> direct worker
//? diag none
