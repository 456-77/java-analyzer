class Main {
    int binary = 0b1_0;
    long binaryLong = 0B1L;
    int hex = 0x1_F;
    long hexLong = 0x1_dL;
    int doubled = 1__2;
    int octal = 0_7;
    double fraction = 1.5_0e1_0;
    double exponent = 1e-1_0;
    double leadingDot = .5;
    double trailingDot = 1.;
    float hexFloat = 0x1.8p1_0f;
    double suffix = 1_0d;
    int octalDigits = 0777;
    long zeroLong = 0L;
    double decimalWithZero = 09.5;
    double exponentWithZero = 08e1;
    float floatWithZero = 08f;
    double hexExponent = 0x1P-1074;
    double hexFraction = 0x.8p0;
    double minDouble = 4.9e-324;
    float minFloat = 1.4e-45f;
    float roundsToMinFloat = 0.8e-45f;
    float maxFloat = 3.4028235e38f;
    float roundsToMaxFloat = 3.4028235677973366e38f;
    double maxDouble = 1.7976931348623157e308;
    double maxHexDouble = 0x1.fffffffffffffp1023;
    float maxHexFloat = 0x1.fffffep127f;
    float minHexFloat = 0x1p-149f;
    double zeroWithLargeExponent = 0e99999999999;
    double hexZero = 0x0.0p-1075;
    int _1 = 1;
    String escapes = "\b\t\n\f\r\"\'\\\0\377\s";
    String backslash = "\\!";
    String unicode = "\u0041\\u0041";
    char quote = '\'';
    char unicodeChar = '\u00e9';
    char accented = 'é';
    String emoji = "😀";
    // "\!" 1_
    String text = """
        one \
        line \s
        """;
}
//? diag none
