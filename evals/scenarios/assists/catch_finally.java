class Base extends Exception {}
class A extends Base {}
class B extends Base {}
class Main {
    static void take(A ex) {}
    static void take(Base ex) {}
    static void both() throws A, B {}
    static void broad() throws Base {}
    void split() {
        try { both(); } catch (/*@split*/A | B ex) { take(ex); }
    }
    void wider() throws Base {
        try { broad(); } catch (/*@wider*/A ex) {} finally {}
    }
    void cleanup() {
        try { both(); } catch (/*@cleanup*/Base ex) {}
    }
    private void rethrow() throws B {
        try { both(); } catch (/*@move*/A | B ex) { throw ex; }
    }
    private void noMove() {
        try { both(); } catch (/*@later*/A ex) { throw ex; } catch (Base ex) {}
    }
    private int local() throws /*@local*/A { if (true) throw new A(); return 1; }
    void lambda() {
        Runnable r = () -> {
            try { both(); } catch (/*@lambda*/A | B ex) { throw ex; }
        };
    }
    {
        try { both(); } catch (/*@initializer*/A | B ex) { throw ex; }
    }
}
//? assist split_multi_catch split ; has "catch (A caught)" ; has "final Base ex = caught;" ; has "catch (B caught)"
//? assist add_catch_clause wider ; has "catch (A ex) {} catch (Base"
//? assist add_finally_block cleanup ; has "catch (Base ex) {} finally {"
//? assist catch_to_throws move ; has "private void rethrow() throws B, A"
//? noassist catch_to_throws later
//? noassist catch_to_throws lambda
//? noassist catch_to_throws initializer
//? assist throws_to_catch local ; has "catch (A e)" ; has "throw new RuntimeException(e);"
//? assist add_catch_clause cleanup ; has "catch (Base ex) {} catch (RuntimeException"
//? assist catch_alternative_to_throws move ; has "catch (B ex) { throw ex; }"
