//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/NonNull.java
package lombok;
public @interface NonNull {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /jakarta/annotation/Nonnull.java
package jakarta.annotation;
public @interface Nonnull {}
//- /app/Message.java
package app;

import lombok.Data;

@Data
public class Message {
    private String phone;
    private String text;
}
//- /app/Order.java
package app;

import lombok.Data;
import lombok.NonNull;

@Data
public class Order {
    private final String id;
    @NonNull private String owner;
    private int count;
}
//- /app/Parcel.java
package app;

import lombok.Builder;

@Builder
public class Parcel {
    private String address;
    private int weight;
}
//- /app/Jakarta.java
package app;

import jakarta.annotation.Nonnull;
import lombok.Data;

// Lombok versions disagree on whether this field is required
@Data
public class Jakarta {
    @Nonnull private String name;
}
//- /app/Main.java
package app;

class Main {
    void run() {
        new Message();
        new /*@message*/Message("1");
        new Order("id", "owner");
        new /*@order*/Order("id");
        new Parcel("address", 1);
        new /*@parcel*/Parcel("address");
        new Jakarta("name");
    }
}
//? diag argument-mismatch message
//? diag argument-mismatch order
//? diag argument-mismatch parcel
//? diag exact
