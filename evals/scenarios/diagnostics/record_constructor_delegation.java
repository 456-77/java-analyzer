// issue #599：非规范构造器必须用 `this(...)` 委托给同一个记录的另一个构造器。
record A(int x) { /*@a*/A(String s) { } }
record B(int x) { /*@b*/B(String s) { super(); } }
record C(int x) { C(String s) { this(1); } }
record D(int x) { D(int x) { this.x = x; } }
record E(int x) { E { } }
//? diag invalid-record-constructor a
//? diag invalid-record-constructor b
//? diag exact
