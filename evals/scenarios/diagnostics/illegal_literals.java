class Main {
    int binary = /*@binary*/0b;
    long binaryLong = /*@binaryLong*/0BL;
    int trailing = /*@trailing*/1_;
    int hex = /*@hex*/0x_1;
    double fraction = /*@fraction*/1_.5;
    double exponent = /*@exponent*/1e_5;
    long suffix = /*@suffix*/1_L;
    String escape = "ok /*@escape*/\!";
    char escapedChar = '/*@escapedChar*/\q';
    char emoji = /*@emoji*/'😀';

    int octal = /*@octal*/08;
    long octalLong = /*@octalLong*/0_8L;
    int octalEscaped = /*@octalEscaped*/\u0030\u0039;
    int noHexDigits = /*@noHexDigits*/0x;
    long noHexDigitsLong = /*@noHexDigitsLong*/0xL;
    double hexNoExponent = /*@hexNoExponent*/0x1.0;
    double hexFractionOnly = /*@hexFractionOnly*/0x.8;
    double emptyHexExponent = /*@emptyHexExponent*/0x1p;
    double emptyExponent = /*@emptyExponent*/1e;
    double signOnlyExponent = /*@signOnlyExponent*/1e+;
    float floatTooLarge = -/*@floatTooLarge*/1e39f;
    float floatTooSmall = /*@floatTooSmall*/1e-50f;
    double doubleTooLarge = /*@doubleTooLarge*/1e400;
    double doubleTooSmall = /*@doubleTooSmall*/1e-400;
    float hexFloatTooLarge = /*@hexFloatTooLarge*/0x1p128f;
    double hexDoubleTooSmall = /*@hexDoubleTooSmall*/0x1p-1075;

    @SuppressWarnings("/*@annotation*/\c")
    String text() {
        return """
            line /*@textBlock*/\!
            """;
    }

    double large() {
        int sum = 0;
        for (int i = 0; i < 10; i++) {
            sum += i * 2;
            sum -= i / 3;
            sum ^= i << 1;
            sum |= i >> 2;
            System.out.println("sum is " + sum + " at " + i + " of the loop");
            System.out.println("this body is large enough to be analysed on its own");
            System.out.println("so the check also runs on separately cached bodies");
            System.out.println("one more line of padding to pass the size threshold");
        }
        return sum + /*@inLargeBody*/0x1_p1_;
    }
}
//? diag illegal-literal binary
//? diag illegal-literal binaryLong
//? diag illegal-literal trailing
//? diag illegal-literal hex
//? diag illegal-literal fraction
//? diag illegal-literal exponent
//? diag illegal-literal suffix
//? diag illegal-literal escape
//? diag illegal-literal escapedChar
//? diag illegal-literal emoji
//? diag illegal-literal annotation
//? diag illegal-literal textBlock
//? diag illegal-literal inLargeBody
//? diag illegal-literal octal
//? diag illegal-literal octalLong
//? diag illegal-literal octalEscaped
//? diag illegal-literal noHexDigits
//? diag illegal-literal noHexDigitsLong
//? diag illegal-literal hexNoExponent
//? diag illegal-literal hexFractionOnly
//? diag illegal-literal emptyHexExponent
//? diag illegal-literal emptyExponent
//? diag illegal-literal signOnlyExponent
//? diag illegal-literal floatTooLarge
//? diag illegal-literal floatTooSmall
//? diag illegal-literal doubleTooLarge
//? diag illegal-literal doubleTooSmall
//? diag illegal-literal hexFloatTooLarge
//? diag illegal-literal hexDoubleTooSmall
//? diag exact
