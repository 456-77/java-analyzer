import java.util.Comparator;

class Main {
    void run() {
        Runnable r = new Runnable() {
            /*@anon_body*/
        };
        Comparator<String> c = new Comparator<String>() {
            /*@generic_body*/
        };
    }
}
//? complete anon_body has run()
//? complete generic_body has "compare(String o1, String o2)"
