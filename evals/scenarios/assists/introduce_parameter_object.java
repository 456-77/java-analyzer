//- /p/Shop.java
package p;
public class Shop {
    public String /*@charge*/charge(String customer, int amount, String currency) {
        return customer + amount + currency;
    }
    String again() {
        return charge("b", 5, "USD");
    }
}
//- /p/Main.java
package p;
class Main {
    String run(Shop shop) {
        return shop.charge("a", 1 + 2, "EUR");
    }
}

//? introduce_parameter_object charge record ChargeParameter amount currency ; has "public record ChargeParameter(int amount, String currency)" ; has "charge(String customer, ChargeParameter chargeParameter)" ; has "chargeParameter.amount() + chargeParameter.currency()" ; has "shop.charge(\"a\", new ChargeParameter(1 + 2, \"EUR\"))" ; lacks "charge(String customer, int amount, String currency)"
//? introduce_parameter_object charge class ChargeParameter amount currency ; has "class ChargeParameter" ; has "chargeParameter.getAmount()" ; has "chargeParameter.getCurrency()"
//? introduce_parameter_object charge record ChargeParameter absent ; fails
