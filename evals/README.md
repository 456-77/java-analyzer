# Evaluations

`ja-eval` checks the analyzer at four levels.

| Check | Input | Reference |
|---|---|---|
| IDE scenarios | `scenarios/<category>/*.java` | Expectations in each scenario |
| javac differential | `javac/*.java` and generated mutants | Diagnostics from `javac` |
| Formatter corpus | Any directory of Java files | Token, syntax, idempotence and indentation invariants |
| Real project | A buildable Maven, Gradle or manual project | The project's own build |

By default, `ja-eval` runs the IDE scenarios and javac differential checks against a real
JDK. Set `JAVA_HOME` to a JDK with `bin/javac`. CI and the checked-in baseline use JDK 25.

## Running

```sh
cargo build --release -p evals
./target/release/ja-eval                    # Scenarios and javac differential checks
./target/release/ja-eval scenarios          # Scenarios only
./target/release/ja-eval javac              # javac differential checks only
./target/release/ja-eval --filter rename    # Names containing rename
./target/release/ja-eval --verbose          # Include passing scenarios in the report
./target/release/ja-eval --json out.json    # Write the full report as JSON
./target/release/ja-eval --update-baseline  # Replace the baseline after a full run
```

The runner exits with a nonzero status for unexpected scenario failures, false positives,
original corpus files rejected by javac, or regressions against the [baseline](#baseline).
Use `--dir` to select a different evaluation directory or `--sites N` to change the maximum
number of mutation sites per operator per corpus file (default 4).

## Scenarios

A scenario is a Java file containing named position markers and expectations. The runner
strips them before analysis. Each `//- /path` line starts a new virtual file. In a
single-file scenario the separator can be omitted.

```java
//- /app/Account.java
package app;

class Account {
    private long /*@balance*/balance;
    long read() { return /*@read*/balance; }
}
//? def read -> balance
```

| Directive | Meaning |
|---|---|
| `def m -> a`, `def m -> lib java.util.List#add`, `def m -> module java.logging`, `def m -> none` | Go to the marked declaration or a library class or member, or expect no result. |
| `typedef m -> ...` | Go to type definition. Uses the same target syntax as `def`. |
| `impl m -> a b` | Go to implementation and expect exactly these targets. |
| `refs m = a b` | Find references and expect exactly these positions, excluding the declaration. |
| `usages [all] [declare] m [complete:true\|false] = a[:access[:kind]]...` | Find usages and expect exactly these positions. `all` also searches open dependency sources; `declare` includes the declaration. Each expected marker may pin `access` (`read`, `write`, `readWrite`, `unknown`) and `kind` (`field`, `getter`, `setter`, `builder`, `method`, `type`, `unknown`); `-` skips one. |
| `beans m toBean = a b?`, `beans m toInjectionPoint = a` | Check exact Spring injection marker targets in the given direction. A `?` suffix denotes a candidate. An empty list expects no marker. |
| `aop m toAdvice = a b`, `aop m toAdvised = a` | Check exact Spring AOP marker targets in the given direction. An empty list expects no marker. |
| `events m toListener = a b`, `events m toPublisher = a` | Check exact Spring event marker targets in the given direction. An empty list expects no marker. |
| `hover m ~ "text"`, `hover m !~ "text"` | Hover contains or omits the given text. This can also check a `var`'s inferred type. |
| `complete m has a b`, `complete m lacks a b`, `complete m first a` | Completion includes or excludes the labels, or ranks the given label first. |
| `complete m order a b c` | These labels appear in order. Other items may appear between them. |
| `insert m label ~ "text" [snippet\|plain]` | The selected completion inserts text containing the given substring. Optionally check the insertion format. |
| `stub ClassName ; has "text" ; lacks "text"` | A library signature stub parses, resolves its types and satisfies the text checks. |
| `stub ClassName ; refs "text" = a b` | Open the library stub, look up references at the first occurrence of the text, and check the references in scenario files. |
| `sig m ~ "text" [active N]` | Check the active signature and optionally the active parameter index. |
| `diag none` | No error-level diagnostics anywhere in the scenario. |
| `diag code m` | A diagnostic with the given code occurs at the marker, at any severity. |
| `diag exact` | The `diag code m` directives account for every error-level diagnostic. |
| `diag only code` | Diagnostics with this code appear only at marked positions listed by `diag code m`, at any severity. |
| `rename m newName ; has "text" ; lacks "text"`, `rename m newName ; fails` | Check the edited text or expect rename to fail. |
| `invert_boolean m newName ; has "text" ; lacks "text"` | Invert a boolean symbol using the dialog's new name, or use `; fails` to expect rejection. |
| `introduce_parameter_object m record\|class TypeName param1 param2 ; has "text"` | Pack the selected named parameters in declaration order into a record or class; check edits including new files. Use `; fails` to expect rejection. |
| `extract_superclass m Parent "moved()" "abstract:kept()" ; has "text"` | Extract a superclass using the dialog's member labels. An `abstract:` entry leaves the implementation in the subclass. Use `; fails` to expect rejection. |
| `assist id m [m2] ; has "text" ; lacks "text"` | Apply a code action at `m` or over `m..m2` and check the result. |
| `assist id m ; fails` | The code action is offered in a disabled state with a reason. |
| `noassist id m [m2]` | The code action is absent at the position or selection. |
| `hint m "label"` | Check for an inlay hint with this label at the marker. |
| `symbol "query" "name" m` | Workspace symbol results include this name at the marked position. |
| `xfail reason` | Mark a known failure. The runner reports if the scenario unexpectedly passes. |

File separators take optional attributes.

| Separator | Meaning |
|---|---|
| `//- /app/Service.java` | File in the main source root. `root:main` is also accepted. |
| `//- /app/ServiceTest.java root:test` | File in the test source root. |
| `//- /org/testing/Checks.java lib:test-support scope:test` | Compile this source into a dependency jar. Scopes are `compile` (the default), `provided`, `runtime` and `test`. |
| `//- /kotlin/Tool.java libdir:kotlin` | Compile this source into a class-file directory instead of a jar, for example to model compiled Kotlin output. |
| `//- /app/Service.java formatted` | Expect this entire text after formatting the preceding file at the same path. For code already formatted, repeat its contents. |
| `//- /app/Service.java before` | Supply the same file's original text for a simulated editor edit, for example to establish the old declaration for `change_signature`. |
| `//- /org/core/Repo.java lib:core open` | Compile a library source file and open it in the analyzer as library source, as after navigation. Markers can be used in the opened file. |
| `//- /java/lang/Class.java open` | Open source for a class already on the class path, such as a JDK class. The supplied source can contain only the relevant members. |
| `//- /app/Service.java module:app` | Assign the file to the named scenario module. |

Without explicit modules, scenarios using libraries or test roots are set up as one module
with main and test source roots. To model several modules, use `//? module app core lib:tools@test`.
Dependency tokens can refer to a module, a module's test output (`core/tests`) or a library.
Append `@compile`, `@provided`, `@runtime` or `@test` to set the dependency's scope.
Use `//? level 25 preview` to set the language level and enable preview, or omit `preview`
to set just the language level.

Keep scenarios focused on one topic, with a descriptive name in the corresponding category
directory. For diagnostics, put positive and negative cases together and use `diag exact`
to catch extra errors. Use `xfail` for an outstanding analyzer limitation and record the reason.
It applies to the whole scenario, so isolate failing expectations in their own scenario when
other cases in the same area already pass.

## javac differential testing

Every file in `javac/` is self-contained and must compile. Both javac and the analyzer
check the original files and variants built by applying one syntax-tree mutation at a
time. javac supplies the error lines and categories. It runs with `-Xlint:unchecked`.
On accepted files, including mutants, any analyzer error or an `unchecked` warning on a
line without a javac `unchecked` warning is a false positive.

| Mutation | Change | Typical javac diagnostic |
|---|---|---|
| `undefined-name`, `undefined-method`, `undefined-type` | Replace a variable, method or type name with an undefined name. | `cant.resolve` |
| `wrong-type` | Replace an initializer with an incompatible literal. | `prob.found.req` |
| `to-void` | Change a method's return type to `void`. | `prob.found.req`, `override.incompatible.ret` |
| `nonbool-condition` | Replace an `if` condition with an integer. | `prob.found.req` |
| `bad-operand` | Replace the right operand of an arithmetic or comparison operator with `true`. | `operator.cant.be.applied` |
| `extra-arg` | Add an argument to a method call. | `cant.apply.symbol` |
| `duplicate-local` | Declare another local variable with the same name. | `already.defined` |
| `make-final` | Make a local variable `final`. | `cant.assign.val.to.var` |
| `make-static` | Make an instance method `static`. | `non-static.cant.be.ref`, `override.static` |
| `narrow-access` | Change a method from `public` to `private`. | `override.weaker.access` |
| `drop-override` | Remove a method annotated with `@Override`. | `does.not.override.abstract` |
| `drop-case` | Remove the last branch of a switch expression. | `not.exhaustive` |
| `drop-return` | Remove a method's final `return`. | `missing.ret.stmt` |
| `dead-code` | Insert a statement after `return` or `throw`. | `unreachable.stmt` |
| `drop-initializer`, `drop-field-initializer` | Remove a local variable or final field initializer. | `var.might.not.have.been.initialized` |
| `drop-throws` | Remove a method's `throws` clause. | `unreported.exception` |
| `needless-catch` | Wrap a statement in a `try` that catches `IOException`. | `except.never.thrown.in.try` |
| `wrong-type-arg` | Replace a type argument in a declaration. | `prob.found.req` |
| `raw-new` | Remove a constructor's type arguments or diamond. | Often accepted, then compared for unchecked warnings. |
| `raw-local` | Remove type arguments from a local variable's declared type. | `prob.found.req`, or compared for unchecked warnings if accepted. |

The report groups detection rates by javac diagnostic category and mutation operator. A
detection is an analyzer error on the same line as the javac error. Unchecked-warning coverage
is tracked separately for the originals and by mutation operator. Extra reports are analyzer
diagnostics on other lines of a rejected mutant. If javac stops after a type-checking error,
the analyzer's reachability, definite assignment and exception diagnostics do not count
as extra reports.

To add a corpus file, use a standalone Java source that depends only on the JDK and matches
its public class name to the filename. If the analyzer currently flags valid code, capture
it in an `xfail` scenario first. Run the full suite and update the baseline after adding the
file to the corpus.

## Formatter corpus check

```sh
./target/release/ja-eval format-check /path/to/sources
```

This command does not require a JDK. It formats each Java file and checks that the non-whitespace
token sequence remains identical, with comment lines compared after trimming surrounding
whitespace. Formatting must introduce no syntax errors and be idempotent. A leading
closing brace that previously aligned with the start of its statement or declaration
must stay aligned. `--max-misaligned` caps the number of files with newly misaligned
braces and defaults to zero. Exact formatting is tested by the [format scenarios](scenarios/format).

## Real-project check

```sh
./target/release/ja-eval project /path/to/project
```

Build the project first, which also populates its local dependency cache. The runner imports
the project and diagnoses every source file. Error-level diagnostics on a project that
compiles are false positives. `--max-errors` sets a ceiling for known errors and defaults
to zero. Import problems such as missing dependencies or parent POMs fail the check by
default. Use `--allow-incomplete` to inspect a partially imported project.

## Protocol tests

The scenarios call the `ide` API directly. The tests in
[the language server crate](../crates/java-analyzer/src/tests.rs) run full in-process LSP
sessions to check protocol behavior such as completion `textEdit`, `insertTextFormat` and
`sortText`, the client locale and code-lens options. Use
`cargo test -p java-analyzer -- --ignored` to run ignored tests separately.

## Baseline

[`baseline.json`](baseline.json) records passed scenarios by category and the total
detected and reference counts for javac errors and unchecked warnings. In a full,
unfiltered run, the passed scenario count for each category must stay at least as high.
The javac detection counts must stay at least as high
when their corresponding reference totals match. If the totals changed with the corpus or
mutators, review the report and update the baseline from a full run. CI runs this check on
JDK 25 in the `evals` job.
