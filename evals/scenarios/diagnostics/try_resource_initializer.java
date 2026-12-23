import java.io.BufferedReader;
import java.io.Closeable;
import java.io.Reader;
import java.io.StringReader;
import java.util.BitSet;
import java.util.concurrent.locks.Lock;

class Main {
    void fail(Reader reader) throws Exception {
        try (BufferedReader r = /*@unrelated*/new BitSet()) { }
        try (BufferedReader r = /*@wider*/reader) { }
        try (Reader r = /*@literal*/"x") { }
    }

    void accepted(Reader reader, Lock lock, Object object, boolean flag) throws Exception {
        try (Reader r = new BufferedReader(reader)) { }
        try (Reader r = null) { }
        try (Reader r = (Reader) object) { }
        try (Reader r = flag ? new StringReader("x") : reader) { }
        try (AutoCloseable c = lock::unlock) { }
        try (Closeable c = () -> { }) { }
    }
}
//? diag type-mismatch unrelated
//? diag type-mismatch wider
//? diag type-mismatch literal
//? diag exact
