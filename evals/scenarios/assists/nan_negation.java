class Main {
    int classify(double x, float y) {
        /*@branch*/if (x < y) {
            return 1;
        } else {
            return 2;
        }
    }
    boolean both(Double x, int y, boolean valid, long a, char b) {
        return x <= y /*@dm*/&& valid && a > b;
    }
    int boxed(Byte u, Short v, Character w) {
        /*@boxed_branch*/if (u <= v) {
            return w;
        } else {
            return 5;
        }
    }
    int integral(int a, long b) {
        /*@int_branch*/if (a >= b) {
            return 3;
        } else {
            return 4;
        }
    }
}

//? assist invert_if branch ; has "if (!(x < y))" ; lacks "if (x >= y)"
//? assist demorgan dm ; has "return !(!(x <= y) || !valid || a <= b);"
//? assist invert_if boxed_branch ; has "if (u > v)"
//? assist invert_if int_branch ; has "if (a < b)"
