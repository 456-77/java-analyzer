import java.util.ArrayList;
import java.util.List;
import java.util.function.Consumer;
import java.util.function.Supplier;

class Refs {
    List<String> field = new ArrayList<>();

    static List<String> make() {
        return new ArrayList<>();
    }

    void fail(List<String> param, String[] array, Object object) {
        List<String> local = param;
        Consumer<String> onParam = param::/*@param*/addAl;
        Consumer<String> onLocal = local::/*@local*/addAl;
        Consumer<String> onField = field::/*@field*/addAl;
        Consumer<String> onThisField = this.field::/*@thisField*/addAl;
        Consumer<String> onStatic = System.out::/*@static*/printn;
        Consumer<String> onCall = make()::/*@call*/addAl;
        Consumer<String> onNew = new ArrayList<String>()::/*@new*/addAl;
        Consumer<String> onCast = ((List<String>) object)::/*@cast*/addAl;
        Supplier<Integer> onElement = array[0]::/*@element*/size;
        Supplier<Integer> onLiteral = ""::/*@literal*/size;
        Supplier<String> onSuper = super::/*@super*/name;
        param.forEach(local::/*@arg*/addAl);
    }

    void accepted(List<String> param, String[] array, Object object) {
        Consumer<String> onParam = param::add;
        Consumer<String> onStatic = System.out::println;
        Consumer<String> onCall = make()::add;
        Supplier<Integer> onElement = array[0]::length;
        Supplier<Object> onArray = array::clone;
        Supplier<String> onSuper = super::toString;
        var own = new Object() {
            int size() {
                return 1;
            }
        };
        Supplier<Integer> onAnonymous = own::size;
        Supplier<Integer> onAnonymousList = new ArrayList<String>() {
            int own() {
                return 1;
            }
        }::own;
        if (object instanceof String text) {
            Supplier<Integer> onPattern = text::length;
        }
        param.stream().map(s -> (Supplier<Integer>) s::length).forEach(Supplier::get);
    }
}
//? diag unresolved-method param
//? diag unresolved-method local
//? diag unresolved-method field
//? diag unresolved-method thisField
//? diag unresolved-method static
//? diag unresolved-method call
//? diag unresolved-method new
//? diag unresolved-method cast
//? diag unresolved-method element
//? diag unresolved-method literal
//? diag unresolved-method super
//? diag unresolved-method arg
//? diag only unresolved-method
//? diag exact
