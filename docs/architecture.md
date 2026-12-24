# Architecture

## Layers

- `parser` lexes Java and emits parse events. `syntax` turns them into lossless Rowan
  trees and provides typed AST accessors.
- `vfs` manages file identities and changes. `classfile` reads bytecode, archives and JDK
  images. `base-db` defines the Salsa database inputs and shared project types.
  `project-model` imports builds and supplies the module graph and class paths.
- `hir-def` builds the declaration index and signature model. `hir-ty` resolves members
  and infers types. `hir` exposes the semantic queries used by the IDE.
- `ide-db` shares services such as imports, symbol search and Javadoc processing.
  `ide-completion` and `ide-diagnostics` implement completion and diagnostics.
  `ide` provides the public analysis API using `FileId`, `TextSize`, `TextRange` and its
  own result types.
- The `java-analyzer` binary handles LSP transport and protocol conversion. Its `dap`
  subcommand uses the `dap` crate to talk to the debug client over DAP and to the JVM over JDWP.

## Incremental analysis

[Salsa](https://github.com/salsa-rs/salsa) drives analysis queries. Each `SourceFile`
contains its ID, text, file stem and directory. The singleton `Workspace` contains the
file set, project graph, binary class path and resource files such as Spring configuration.

An `ItemTree` captures a source file's declaration signatures independently of its method
bodies and source locations. A body edit can rerun lowering while leaving the `ItemTree`
equal, so queries that depend on the unchanged declaration data can reuse their results.
Inference is lazy per `BodyId`, which can identify a method, field initializer or initializer
block. Body queries can also reuse results when an edit elsewhere shifts a body's location.
Recent syntax trees are held in an LRU cache. Declaration and signature data are cached
separately.

## Incremental reparsing

The `parse` query compares the current text with the previous parse of the file. When the
change is contained inside a suitable braced block and the block grammar consumes the
replacement with balanced braces, `Parse::reparse` splices the new subtree into the old
tree. Other edits fall back to parsing the whole file.

The result must match a full parse node for node. Corpus tests and the `reparse` fuzz
target in `fuzz/` check that invariant.

## AST code generation

`cargo xtask codegen` generates AST structs and enums from `crates/syntax/ast.def` into
`crates/syntax/src/ast/generated.rs`. Accessors in `nodes.rs` and the `SyntaxKind`
definitions are maintained by hand. The generator checks that the syntax kinds referenced
by `ast.def` exist. CI runs `cargo xtask codegen --check` to verify the generated file.

## Shared signature model

Both source declarations and class files lower to `ClassData` with type parameters,
supertypes, fields, methods, modifiers and annotations. Higher layers can use this API for
either origin. Fields and methods are identified by their owning class and an index.

A class has an interned binary name such as `java/util/Map$Entry`. If several modules or
archives define that name, each declaration has a distinct `ClassId`. The context-free
lookup prefers workspace sources, dependencies and then the JDK. Lookup from a source
file uses its module and dependency order, and nested types follow the selected declaration.
References, implementations, type hierarchies and workspace symbols distinguish the
copies. Type compatibility uses the binary name.

Workspace folders that use different JDKs (see
[Multi-root workspaces](configuration.md#multi-root-workspaces)) are analyzed on separate
platforms. A platform is a JDK, the modules that use it and the libraries of those modules, with
its own class path (`base_db::ClassPaths`) and class and symbol indexes; a `ClassId` belongs to one
platform. Analysis of a file only sees its own platform. A search starting from a JDK or library
symbol maps it to the same class or member on every other platform and searches each platform's
files for its own copy. With a single JDK there is one platform.

`hir-def/src/lombok.rs` and the related expansion code add synthesized members according
to Lombok annotations and configuration. Examples include accessors, constructors,
builders and logger fields. Navigation to a synthesized member uses the source field or
class responsible for it.

## Body inference

`hir-ty::infer` walks syntax to resolve names and infer expression types. Results include
types, resolved references, local variables, overload selection and diagnostics. They
can be looked up by source range. Unresolved types are represented as `Ty::Unknown`, and
checks that need a known type can defer reporting when information is missing.

## Concurrency and file changes

The main server thread owns `AnalysisHost` and applies text and project-model updates.
Workers serve requests against `Analysis` snapshots. An update can cancel an in-flight
Salsa query, in which case the server can return LSP `ContentModified`.

The worker pool has a dedicated lane for latency-sensitive work such as completion and
signature help, a regular lane for work such as hover and diagnostics, and limited
background concurrency for index warmup, references and implementations. Clients can
register file watchers through LSP. The server uses `notify` when dynamic registration
is unavailable. Both paths reconcile files against their current state on disk.

## Completion and references

Completion uses a temporary tree with an identifier inserted at the cursor to determine
the syntactic context. It maps nodes before the cursor back to the original file to look
up types and scope.

Find References first filters by identifier text, then resolves matching occurrences to
confirm they refer to the selected declaration. Local symbols and private members can
often be searched within their declaring file.

## Library classes

The class path is scanned in parallel for class summaries such as names, access flags
and supertypes. The disk index is keyed by archive path, size and modification time. Full
class files are parsed on demand.

The IDE layer returns the class and member for a library navigation target. The server
materializes the corresponding file from a sources archive or JDK `src.zip`. When
sources are unavailable it writes a signature stub, with decompiled method bodies if
enabled. Source files can arrive asynchronously and replace open stubs in place. Member
lookup uses the available signature and source location information to locate a declaration.

## Flow analysis and inspections

`ide-diagnostics/src/flow.rs` applies Java's normal-completion rules to reachability and
missing returns in syntactically valid files. It handles labeled jumps and common
`switch` shapes and keeps uncertain paths conservative. Definite assignment follows
structured control flow, combines the states from branches, and accounts for assignments
in `try`, `catch` and `finally`. Separate checks cover blank final fields and dead stores.

`ide-diagnostics/src/exceptions.rs` checks calls and constructors, thrown expressions,
precise rethrows and implicit resource `close()` calls. It uses enclosing `catch` clauses,
method `throws` declarations and the target functional interface of a lambda where known.
The checker skips field and initializer bodies, Lombok `@SneakyThrows` and cases with
unresolved exception information. Other inspections, such as string comparison with
`==` and self-assignment, can operate on expression types without data-flow analysis.

## Source edits

Refactorings and assists build a `SourceChange` with edits grouped by file and optional
file operations. The server translates these into LSP `WorkspaceEdit`. Formatting
returns edits for the requested document or range.

- **Rename** in `ide/src/rename.rs` resolves the override chain and reuses reference search.
  Class renames update constructors and the matching Java file. Record component renames
  include their accessors. A simple name that would resolve to another declaration after a
  field or local rename is qualified (`this.n`, `Outer.this.n`, `Type.n`) by
  `ide/src/rename/capture.rs`. Name conflicts and library declarations can block the operation.
- **Assists** in `ide/src/assists.rs` and its submodules evaluate applicability at the cursor
  or selection and compute the edits. Diagnostic quick fixes share the same infrastructure.
- **Formatting** in `ide/src/formatting.rs` handles indentation, spacing, blank lines, brace
  placement and optional wrapping. The file's effective style comes from the editor and
  server settings and per-directory `.editorconfig`. See [Configuration](configuration.md#code-style-with-editorconfig).
- **Extract method and inline variable** in `ide/src/assists/refactor.rs` use the selected
  code and its surrounding scope. Extract method turns captured locals into parameters
  and can return a single value used after the selection. An escaping control-flow jump
  or several live outputs can block extraction. Inline variable checks assignments and
  whether moving the initializer would change what it reads.
- **Change signature** uses `ide/src/signature_tracker.rs` to capture the original method
  or constructor header before an in-place edit. The tracked range moves with subsequent
  edits and survives save and format. It is released after `java-analyzer.acceptSignature`,
  deletion of the declaration, or document close. `ide/src/change_signature.rs` matches
  parameters by name and then position. It uses the old signature to resolve calls and
  override chains, including calls that no longer resolve against the edited declaration.
  Unsafe changes, such as discarding an argument with side effects, return a reason and
  location. The explicit dialog request uses the same refactoring machinery.
- **Move class** in `ide/src/move_class.rs` handles `workspace/willRenameFiles`. It updates
  package declarations and imports when a Java file or package directory moves. A file
  rename within its directory can also rename its matching top-level class.
- **Code lenses** in `ide/src/code_lens.rs` use syntax to identify declarations. Counts are
  computed in `codeLens/resolve`. **Inlay hints** in `ide/src/inlay_hints.rs` expose inferred
  `var` types, unambiguous parameter names and types along multiline call chains.

## Tests and benchmarks

- Syntax corpus files live under `crates/syntax/test_data`. Valid files must parse without
  errors, malformed files must recover, and both must round-trip their text.
- `fuzz/` contains `parse` for lossless parsing and `reparse` for incremental/full
  equivalence. `cargo bench -p syntax` benchmarks both whole-file and incremental parsing.
- The LSP tests in `crates/java-analyzer/src/tests.rs` run in-process client/server
  sessions over memory channels, including manually configured and Maven projects.
- `test-fixture` supports inline multi-file fixtures with a `$0` cursor marker and a
  minimal `java.lang` and `java.util` called `minicore` for tests that do not require a JDK.
- `java-analyzer parse` and `java-analyzer analysis-stats` exercise real sources and
  report parse errors, known-type coverage and diagnostics. The [evaluation harness](../evals/README.md)
  covers IDE scenarios, compiler comparisons and real projects.
