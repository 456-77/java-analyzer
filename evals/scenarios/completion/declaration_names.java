import java.util.List;
import java.util.Map;

class Main {
    static class OrderService {}
    static class UserRepository {}

    private OrderService /*@field_name*/;
    private List<UserRepository> /*@list_name*/;
    private UserRepository[] /*@array_name*/;

    void run(OrderService /*@param_name*/, Map<String, Integer> /*@map_name*/) {
        OrderService /*@local_name*/ = null;
        UserRepository ur/*@prefix_name*/;
        for (UserRepository /*@for_name*/ : repos()) {}
    }

    void taken(OrderService orderService) {
        OrderService /*@taken_name*/;
    }

    List<UserRepository> repos() { return null; }
}
//? complete field_name has orderService service
//? complete field_name first orderService
//? complete list_name has userRepositories userRepositoryList repositories
//? complete list_name first userRepositories
//? complete array_name has userRepositories repositories
//? complete param_name has orderService service
//? complete map_name has map
//? complete local_name has orderService service
//? complete prefix_name has userRepository
//? complete for_name has userRepository repository
//? complete taken_name has service
//? complete taken_name lacks orderService
