# Editor integration

java-analyzer communicates over LSP on standard input and output. Put the executable on
`PATH` and configure your editor to start it for Java files. Pass server options in
`initializationOptions`. See [Configuration](configuration.md).

The debugger runs as a separate subcommand, `java-analyzer dap`. See
[Debugging](#debugging).

## VS Code

The extension in [editors/code](../editors/code) starts the server and passes editor settings
to it. Build and install the extension from the repository root.

```sh
cd editors/code
npm ci
npm run package                                   # Build java-analyzer-<version>.vsix
code --install-extension java-analyzer-*.vsix
```

- Set `java-analyzer.server.path` to use an executable outside `PATH`. Changing it or
  `java-analyzer.server.extraEnv` restarts the server.
- Set server options under `java-analyzer.*`, such as `java-analyzer.jdkHome` or
  `java-analyzer.completion.autoImport`. Changes are sent to the running server.
- The extension handles Java and Spring Boot `application*` / `bootstrap*` configuration
  files with `.properties`, `.yml` or `.yaml` extensions.
- Click a reference or implementation count above a declaration to open the list in a peek view.
- Use debug type `java-analyzer` for `launch` or `attach`. VS Code offers snippets in
  `launch.json`. See [Debugging](#debugging).
- Use **java-analyzer: Restart Server** or **java-analyzer: Show Output** from the command
  palette. The *java-analyzer* output channel has the server logs. Set `JA_LOG` via
  `java-analyzer.server.extraEnv` to change the log level.

Disable other Java language extensions in this workspace to avoid duplicate responses.

## Neovim 0.11 and later

```lua
-- ~/.config/nvim/lsp/java_analyzer.lua
return {
  cmd = { "java-analyzer" },
  filetypes = { "java" },
  root_markers = {
    "java-analyzer.toml",
    "settings.gradle", "settings.gradle.kts",
    "pom.xml", "build.gradle", "build.gradle.kts",
    ".git",
  },
  init_options = {
    -- jdkHome = "/path/to/jdk",
    completion = { autoImport = true, postfix = true },
  },
}
```

```lua
-- init.lua
vim.lsp.enable("java_analyzer")
```

To open references and implementations from a code lens, add
`codeLens = { command = "java-analyzer.showLocations" }` to `init_options` and register
the command below. It puts the locations in the quickfix list.

```lua
vim.lsp.commands["java-analyzer.showLocations"] = function(command, ctx)
  local client = vim.lsp.get_client_by_id(ctx.client_id)
  local items = vim.lsp.util.locations_to_items(command.arguments[3], client.offset_encoding)
  vim.fn.setqflist({}, " ", { title = command.title, items = items })
  vim.cmd.copen()
end
```

For Neovim 0.10, start the server with `vim.lsp.start`.

```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = "java",
  callback = function(args)
    vim.lsp.start({
      name = "java_analyzer",
      cmd = { "java-analyzer" },
      root_dir = vim.fs.root(args.buf, { "pom.xml", "settings.gradle", "build.gradle", ".git" }),
    })
  end,
})
```

## Helix

```toml
# ~/.config/helix/languages.toml
[language-server.java-analyzer]
command = "java-analyzer"

[language-server.java-analyzer.config]
# jdkHome = "/path/to/jdk"
completion = { autoImport = true, postfix = true }

[[language]]
name = "java"
language-servers = ["java-analyzer"]
roots = ["java-analyzer.toml", "settings.gradle", "settings.gradle.kts", "pom.xml", "build.gradle"]
```

Run `hx --health java` to check that Helix can find the server.

## Zed

Register the server in a Zed extension's `extension.toml` and have
`language_server_command` return the `java-analyzer` executable. Then enable it in
`settings.json`. See the [Zed language extension guide](https://zed.dev/docs/extensions/languages#language-servers).

```json
{
  "languages": {
    "Java": { "language_servers": ["java-analyzer"] }
  },
  "lsp": {
    "java-analyzer": {
      "initialization_options": {
        "completion": { "autoImport": true }
      }
    }
  }
}
```

## Claude Code

The repository root is a Claude Code plugin marketplace. The plugin in
[editors/claude-code](../editors/claude-code) registers the language server. Make
`java-analyzer` available on `PATH` before installing it.

```sh
claude plugin marketplace add l0ng-ai/java-analyzer
claude plugin install java-analyzer@java-analyzer
```

Claude receives diagnostics after editing Java files and can use its `LSP` tool for
definitions and references. Diagnostics and navigation results depend on project import
finishing. Disable other Java LSP plugins, such as `jdtls-lsp`, to avoid duplicate responses.

To set options, copy `editors/claude-code`, add `initializationOptions` in the copy's
`.lsp.json` and load it with `claude --plugin-dir <directory>`. Use nested objects such as
`{ "gradle": { "enabled": false } }` for server settings.

## Spring Boot configuration files

The server handles `application*.properties`, `application*.yml`, `application*.yaml`
and their `bootstrap*` equivalents. Completion offers full dotted keys in properties
files and the next key segment at the current YAML indent, with the separator and
indentation to insert. Value completions include booleans, enum constants and metadata
hints. Hover shows the type, default and documentation. Go to definition opens the
corresponding `@ConfigurationProperties` field or the library class declaring the
property. Diagnostics flag deprecated keys and unknown keys in known groups.

Known keys come from `@ConfigurationProperties` in workspace sources and from
`META-INF/spring-configuration-metadata.json` and
`META-INF/additional-spring-configuration-metadata.json` in dependencies and build output.
The editor must send these files to java-analyzer. The server filters unrelated YAML
and properties files.

In Neovim, add the `yaml` and `jproperties` file types and use `root_dir` to restrict
activation to the intended files.

```lua
-- ~/.config/nvim/lsp/java_analyzer.lua
return {
  cmd = { "java-analyzer" },
  filetypes = { "java", "yaml", "jproperties" },
  root_dir = function(bufnr, on_dir)
    local name = vim.fs.basename(vim.api.nvim_buf_get_name(bufnr))
    if vim.bo[bufnr].filetype ~= "java"
      and not (name:match("^application") or name:match("^bootstrap")) then
      return
    end
    on_dir(vim.fs.root(bufnr, { "java-analyzer.toml", "settings.gradle", "pom.xml", "build.gradle", ".git" }))
  end,
}
```

In Helix, add the server to the `yaml` and `properties` languages. Helix attaches servers
by language, so you can keep the existing YAML server in the list.

```toml
# ~/.config/helix/languages.toml
[[language]]
name = "yaml"
language-servers = ["yaml-language-server", "java-analyzer"]

[[language]]
name = "properties"
language-servers = ["java-analyzer"]
```

In Zed, declare YAML and Java Properties in the extension's `language_servers` entry
and configure those languages in `settings.json`.

```json
{
  "languages": {
    "YAML": { "language_servers": ["yaml-language-server", "java-analyzer"] },
    "Java Properties": { "language_servers": ["java-analyzer"] }
  }
}
```

## Change signature

Edit a method or constructor declaration in place and choose **Update usages to the new
signature** in the code actions on the declaration. The refactoring handles parameter
changes, edits to the name or return type, and updates to callers, the override chain,
compatible method references and Javadoc. The server tracks the original signature
through saves, formatting and unrelated edits. Upon applying the refactoring, the client
runs the accompanying `java-analyzer.acceptSignature` command to clear that state.
Clients supporting disabled code actions display the reason and location when an edit
is unsafe, for example when it would remove an argument with side effects.

## Source actions on save

`source.organizeImports` removes unused imports, sorts them and adds unambiguous missing
imports. `source.fixAll` applies behavior-preserving fixes, such as simplifying redundant
calls, avoiding unnecessary boxing, using a diamond or removing unused labels.

In VS Code, enable these actions with `editor.codeActionsOnSave`.
See [VS Code's save action settings](https://code.visualstudio.com/updates/v1_85#_code-actions-on-save-and-auto).

```json
{
  "[java]": {
    "editor.codeActionsOnSave": {
      "source.organizeImports": "explicit",
      "source.fixAll": "explicit"
    }
  }
}
```

In Neovim, a save hook must wait for the code actions and any resolution requests before
the buffer is written. The example below requests each action from java-analyzer in turn.
See the [Neovim LSP reference](https://neovim.io/doc/user/lsp.html).

```lua
vim.api.nvim_create_autocmd("BufWritePre", {
  pattern = "*.java",
  callback = function(event)
    local clients = vim.lsp.get_clients({ bufnr = event.buf, name = "java_analyzer" })
    local client = clients[1]
    if not client then
      return
    end
    for _, kind in ipairs({ "source.organizeImports", "source.fixAll" }) do
      local params = {
        textDocument = vim.lsp.util.make_text_document_params(event.buf),
        range = {
          start = { line = 0, character = 0 },
          ["end"] = { line = 0, character = 0 },
        },
        context = { diagnostics = {}, only = { kind } },
      }
      local response = client:request_sync("textDocument/codeAction", params, 2000, event.buf)
      for _, action in ipairs((response and response.result) or {}) do
        if action.data and not action.edit then
          local resolved = client:request_sync("codeAction/resolve", action, 2000, event.buf)
          action = (resolved and resolved.result) or action
        end
        if action.edit then
          vim.lsp.util.apply_workspace_edit(action.edit, client.offset_encoding)
        end
      end
    end
  end,
})
```

In Zed, set `code_actions_on_format` and enable format on save if you want the actions
to run on save.

```json
{
  "languages": {
    "Java": {
      "code_actions_on_format": { "source.organizeImports": true, "source.fixAll": true }
    }
  }
}
```

## Extension requests

The server advertises custom requests as method-name keys with the value `true` in
`initialize` response `capabilities.experimental`.

### `java-analyzer/classFile`

Find a source file to open given a binary class name or class file location. This is
useful for stack frames, stack trace links and jar browsers.

```jsonc
// Container path or file URI and class entry name
{ "archive": "/home/u/.m2/.../guava-33.jar", "entry": "com/google/common/collect/ImmutableList.class" }
// Binary class name
{ "binaryName": "java.util.ArrayList$Itr" }
// A class file
{ "archive": "file:///home/u/Desktop/Tool.class" }
```

The response is `{ "uri": "file:///..." }`, or `null` if the class cannot be found.

- Library and JDK files are materialized in the cache, just as for Go to Definition.
  The server extracts sources when available or generates a stub. When a download
  succeeds the stub is replaced in place. See `downloadSources` and `decompiler` in
  [Configuration](configuration.md).
- Workspace classes resolve to their source files. An `archive` that names a module's
  output directory, such as `target/classes` or `build/classes/java/main`, selects that
  module's copy of any duplicate class. A jar `archive` likewise selects that jar's copy
  when several jars on the class path contain the same class.
- A class file outside the workspace and the class path, given as a directory `archive`
  with an `entry` or as the `archive` itself, gets a stub like a library class without
  sources. Only that file is read, so `binaryName` alone does not find it, nested
  classes in other files are left out, and the file of a nested, local or anonymous class
  (`Outer$Inner.class`, `Outer$1.class`) gets a stub of that class alone.
- Otherwise nested, local and anonymous classes map to the outermost source file. The request
  accepts archive entry prefixes for multi-release jars (`META-INF/versions/N/`), jmods
  (`classes/`) and JDK images (the module name).
- A `module-info.class` entry is a module descriptor, not a class: it is decompiled to a
  `module-info.java` file instead of being resolved as a binary class name.
- Requests wait for project import when required and can be canceled with `$/cancelRequest`.

### `java-analyzer/sourceOrigin`

Find the archive that provided a materialized library or JDK source file. Editors can use
this to show the owning jar in a tab or select it in a library view. The parameter is
`{ "uri": "file:///..." }`.

```jsonc
// Source extracted from an archive
{
  "archive": "file:///usr/lib/jvm/jdk-21/lib/src.zip",
  "entry": "java.base/java/util/ArrayList.java",
  "binaryArchive": "file:///usr/lib/jvm/jdk-21/lib/modules",
  "decompiled": false
}
// Stub generated from a class file
{ "archive": "file:///home/u/.m2/.../demo-1.0.jar", "entry": "org/demo/Bar.class", "decompiled": true }
```

`archive` identifies the container and `entry` gives the path inside it. For a source file,
`entry` includes the full archive path, including the module directory in JDK 9+ source
archives. `binaryArchive` identifies the corresponding binary container, such as
`lib/modules` or `lib/ct.sym` for earlier platform APIs. For a generated stub, `archive`
and `entry` identify the outermost class file and `decompiled` is `true`.

If a download replaces a stub, subsequent requests report the source archive. Origin data
is persisted in the cache and survives a server restart. Workspace files and files with
no recorded origin return `null`.

### `java-analyzer/attachSources`

Attach a sources jar or zip to a binary archive after a user chooses or downloads it.

```jsonc
// Parameters: binary jar and selected sources archive, as paths or file URIs
{ "archive": "file:///home/u/.m2/.../demo-1.0.jar", "sources": "file:///home/u/Downloads/demo-src.zip" }
// Result
{ "attached": true, "sources": "file:///home/u/Downloads/demo-src.zip" }
```

With `sources` omitted, the server looks for a local sibling `<name>-sources.jar` in
Maven's repository or a source archive in the same Gradle cache version under another
hash directory. If none is found, it returns `attached: false`. The request itself
does not trigger a download.

Existing stubs are replaced in place on attachment. Future navigation and `classFile`
open the sources, and hover documentation and parameter names update. An explicit
attachment replaces the previous one and survives project reimport within the same
server session.

### `java-analyzer/replaceLibraries`

Replace the external libraries the server owns for each project. It is meant for
compiled classes that are not part of the build-system class path: the compiled
Kotlin output of OpenIDEA's Kotlin bridge, annotation-processor output, or any
class-file directory or jar an editor keeps in sync. The analysis is language-neutral;
no source files are parsed.

```jsonc
// Parameters
{
  "projects": [
    {
      "uri": "file:///work/app",              // module root, or any path in the module
      "libraries": [
        { "path": "/work/.openidea/kotlin/main", "test": false },
        { "path": "/work/.openidea/kotlin/test", "test": true },
        { "path": "/work/libs/extra.jar" }
      ]
    }
  ]
}
// Result
{
  "changed": 1,
  "projects": 1,
  "libraries": 3,
  "missing": [],
  "unresolved": []
}
```

- The request is a **full snapshot**, not an incremental update. Projects omitted
  from `projects`, or libraries omitted from a project's `libraries`, are removed
  from the server's owned set. `{ "projects": [] }` withdraws everything. Libraries
  contributed by Maven, Gradle, `java-analyzer.toml` or workspace sources are not
  affected.
- A path may be a jar or a directory of class files; directories are read
  recursively, including nested packages. Paths must be absolute; a `file:` URI is
  also accepted. A missing path is kept in the snapshot but contributes no classes
  and is listed in `missing`; send the snapshot again after the build produces it.
- Class directories are not cached on disk: every request re-reads them, so a
  client that rebuilds into the same directory only has to resend the snapshot.
  When the classes and their summaries did not change, the response is
  `changed: 0` and the server does not rebuild the class path or refresh
  diagnostics. Publishing a fresh directory per build also works.
- A class that exists both in workspace sources and in a managed directory
  resolves to the workspace source. Passing `target/classes` next to `src` is
  therefore safe: the source declaration wins.
- `test: true` puts a library on the module's test class path: `projectClasspath`
  with `scope: "test"` includes it, `runtime` does not. For now, name resolution
  sees all class-path entries regardless of `test`; the flag controls the runtime
  class path and future scope filtering.
- The analysis class path is shared by the whole workspace: a library added for one
  module can be resolved from any module. The per-project mapping controls the
  runtime class path (`projectClasspath`) and leaves room for scope-aware
  resolution later.
- The project `uri` resolves like `projectClasspath`: a module root, a source file
  or any path inside a module. A URI outside every module is listed in `unresolved`
  and does not fail the whole request.
- The snapshot is kept in memory and reapplied after project reimport within the
  same server session; it is not written to disk. Send it again after the server
  restarts. Only entries added by this request are replaced; attached sources and
  workspace sources stay.
- `changed` is the number of modules whose owned library set changed; when the
  snapshot is identical but a directory's classes changed, it is `1`. The server
  refreshes diagnostics and semantic tokens after a change, so open files see the
  new APIs; an unchanged snapshot does not trigger a refresh.
- Requests wait for project import and support `$/cancelRequest`. Relative library
  paths return `InvalidParams`; a project URI that does not belong to a module is
  reported in `unresolved`, not as an error.
- `java-analyzer dap` imports the project on its own and does not see this in-memory
  snapshot. When launching with extra libraries, pass the paths from
  `projectClasspath` as `classPaths`.

### `java-analyzer/projectClasspath`

Get a module's runtime or test class path and JDK to launch an application or tests.
The debug adapter uses this project model when explicit paths are omitted.

```jsonc
// Parameters
{ "uri": "file:///.../app/src/main/java/com/foo/App.java", "scope": "runtime" }
// Result
{
  "module": "app",
  "projectRoot": "/abs/app",
  "scope": "runtime",
  "classPaths": ["/abs/app/target/classes", "/abs/core/target/classes", "/home/u/.m2/repository/.../x.jar"],
  "modulePaths": [],
  "outputDirs": ["/abs/app/target/classes"],
  "jdkHome": "/abs/jdk",
  "jdkVersion": 17,
  "languageLevel": 17,
  "encoding": "UTF-8",
  "jdkWarning": null
}
```

- `uri` can identify a source file or another path inside the module, including the
  module directory. A path outside the project returns `RequestFailed`.
- `scope` is `runtime` or `test`. When omitted, the source root determines the scope.
  Test requests put test outputs first and include test-scoped dependencies. Both scopes
  include the module's provided dependencies for launches outside a container.
  Test and provided dependencies of Maven dependency modules do not propagate.
- `classPaths` lists existing output directories for the module and its dependencies,
  then dependency jars. The chosen version for each Maven group, artifact and classifier
  appears once. A workspace module's output directory takes precedence over its jar.
  Build the project first so the output directories exist.
- `outputDirs` lists the module's output paths from the project model, including paths
  that do not exist yet. `modulePaths` is currently empty.
- `jdkHome` and `jdkVersion` come from the [selected JDK](configuration.md#jdk-selection).
  They are `null` when a JDK is unavailable. `jdkWarning` reports an older JDK than the
  requested language level and is otherwise `null`.
- `encoding` is the declared source-file encoding, or `null`. Maven uses the compiler
  plugin's `<encoding>` or the potentially inherited `project.build.sourceEncoding`.
  Gradle uses `compileJava.options.encoding`. The debug adapter uses this value as
  `-Dfile.encoding=<encoding>` if the client leaves that VM argument unset.
- Requests wait for project import and can be canceled with `$/cancelRequest`.
- Gradle dependency jars come from the compile class path. Dependencies declared only as
  `runtimeOnly` are omitted.

### `java-analyzer/springBeanMarkers`

Return both directions of Spring bean injection for an open Java file. An injection
point points to its beans with `toBean`. A bean class or factory method points to
its injection points with `toInjectionPoint`. The pairing rules are the same as for
Go to Implementation on injection points and Find References on beans.

```jsonc
// Parameters
{ "textDocument": { "uri": "file:///.../OwnerController.java" } }
// Result
{
  "markers": [
    {
      "range": { "start": { "line": 9, "character": 52 }, "end": { "line": 9, "character": 57 } },
      "name": "clock",
      "direction": "toBean",            // or "toInjectionPoint"
      "targets": [
        {
          "location": {
            "uri": "file:///.../AppConfig.java",
            "range": { "start": { "line": 6, "character": 10 }, "end": { "line": 6, "character": 15 } }
          },
          "label": "clock · AppConfig.clock()",
          "resolution": "resolved"      // or "candidate"
        }
      ]
    }
  ]
}
```

- A marker's `range` covers its field, parameter, class or method name. A target's
  location covers the corresponding name. Positions use the negotiated encoding.
  Markers sort by range and direction, targets by URI and range. Empty results use
  an empty `markers` array.
- `resolution` is `resolved` for unambiguous injection and all members of a collection
  injection. If a single-value injection still has several matching beans, each is
  a `candidate`. The value is the same in both directions. This matching considers
  workspace definitions and omits profiles, conditional activation and library
  auto-configuration.
- A field assigned from an injected constructor parameter can also have a `toBean`
  marker. The bean's reverse marker lists the constructor parameter only.
- Requests wait for project import and support `$/cancelRequest`. A workspace change
  that interrupts a request produces `ContentModified`.

To refresh visible files after a Java or build-file edit or after project import, declare
`"java-analyzer/springBeanMarkersChanged": true` in the client's
`initialize.capabilities.experimental`. The server then sends
`java-analyzer/springBeanMarkersChanged` with an empty object. Updates within about
300 milliseconds are batched into one notification.

### `java-analyzer/springAopMarkers`

Return Spring AOP markers for an open Java file. An advised method points to its advice
with `toAdvice`, and an advice method points to the methods it advises with `toAdvised`.
Both directions use the same pointcut matching rules.

```jsonc
// Parameters
{ "textDocument": { "uri": "file:///.../Checkout.java" } }
// Result
{
  "markers": [
    {
      "range": { "start": { "line": 4, "character": 18 }, "end": { "line": 4, "character": 26 } },
      "name": "checkout",
      "direction": "toAdvice",          // or "toAdvised"
      "targetCount": 1,                 // Number of distinct targets, always positive
      "targets": [                      // Inline for toAdvice; empty for toAdvised
        {
          "location": { "uri": "file:///.../AuditAspect.java", "range": { "start": { "line": 12, "character": 16 }, "end": { "line": 12, "character": 21 } } },
          "label": "AuditAspect.audit",
          "adviceKind": "before",       // before | after | afterReturning | afterThrowing | around
          "order": 1                    // Spring order, or null if unknown
        }
      ]
    }
  ]
}
```

- `range` covers the declaring method name, and target ranges cover the corresponding
  names. Positions use the negotiated encoding. Markers sort by range and direction.
  `toAdvice` targets sort by Spring order, lowest first with unknown order last,
  then by URI and range. `toAdvised` has an empty `targets` array. Use
  [springAopAdvised](#java-analyzerspringaopadvised) to fetch those targets on demand.
  `targetCount` counts distinct methods and is always positive. When there are no
  matches, the server omits the marker.
- Aspects are concrete bean classes directly annotated with `@Aspect`. They can be
  registered by a stereotype or by a `@Bean` method's declared return type. The first
  AspectJ annotation on each method wins in the order used by Spring
  (`@Pointcut`, `@Around`, `@Before`, `@After`, `@AfterReturning`, `@AfterThrowing`).
  `@Pointcut` declares a reusable pointcut. A method that is both advice and advised
  can have one marker in each direction.
- Pointcut text comes from `value`, with the first nonempty `pointcut` attribute taking
  precedence for `@AfterReturning` and `@AfterThrowing`. The text must be a string
  literal or a concatenation of literals. The `returning` and `throwing` bindings
  do not affect matching. Named pointcuts can be referenced as `Type.name()` or with
  a fully qualified type.
- Unqualified types, including patterns such as `*Service`, are looked up in the
  pointcut's package and `java.lang`. Imports do not participate. `*` matches any type.
  If a non-wildcard type in `@annotation` or `@within` cannot be resolved, the advice
  does not produce markers.
- `adviceKind` and `order` describe an advice target and are `null` for advised
  method targets. For aspects implementing `org.springframework.core.Ordered`,
  `getOrder()` is read if its body is a single return of a constant. Otherwise an
  aspect that does not implement `Ordered` can supply a constant `@Order` on the
  class. Unknown values are `null`.
- Requests wait for project import and support `$/cancelRequest`. A workspace change
  that interrupts a request produces `ContentModified`.

For refreshes, declare `"java-analyzer/springAopMarkersChanged": true` in the client's
`initialize.capabilities.experimental`. The server then sends
`java-analyzer/springAopMarkersChanged` with an empty object after Java or build-file
changes or project import. Refresh visible files on receipt. The server batches updates
within about 300 milliseconds.

Supported pointcut expressions include `execution`, `within`, `@annotation`, `@within`,
named pointcut references, `&&`, `||`, `!` and parentheses. Parameter and return type
patterns allow arrays and varargs, including multiple array dimensions. Annotation
designators examine directly declared annotations. `execution` requires the specified
modifiers and matches the erased return type. It accepts a `throws` clause syntactically
without using it for matching. For `com.x..*(..)`, the declaring type pattern is
`com.x..*`.

Join points are concrete, proxyable instance methods on workspace bean classes other
than the aspects themselves. Static, private, final and abstract methods, constructors
and static initializers are excluded. Interface-to-implementation dispatch is outside
this model, so to match an implementation use `CacheService+` or its concrete type in
place of `CacheService` in `execution(* app.CacheService.get(..))`. Named pointcuts are
looked up in their declaring type, without an inheritance search. XML `<aop:config>`,
introductions such as `@DeclareParents`, `bean(...)`, runtime designators (`args`,
`target`, `this`), Kotlin aspects, profiles, conditional activation and library classes
are outside this analysis. An unsupported designator makes the advice yield no markers.

### `java-analyzer/springAopAdvised`

Fetch the targets of a `toAdvised` marker when the user opens it. Send the marker's
`range.start` as `position`, using the negotiated position encoding.

```jsonc
// Parameters
{
  "textDocument": { "uri": "file:///.../AuditAspect.java" },
  "position": { "line": 12, "character": 16 }
}
// Result
{
  "targets": [
    {
      "location": {
        "uri": "file:///.../OrderService.java",
        "range": { "start": { "line": 8, "character": 16 }, "end": { "line": 8, "character": 21 } }
      },
      "label": "OrderService.place",
      "adviceKind": null,
      "order": null
    }
  ]
}
```

Targets are sorted and deduplicated by URI and range. Their `adviceKind` and `order`
are always `null`. The target count matches the corresponding marker. If the position
does not identify an advice method name in the open file, the response is empty.
The request has the same import, cancellation and content modification behavior as
`springAopMarkers`.

### `java-analyzer/springEventMarkers`

Return Spring event markers for an open Java file. A `publishEvent` call points to the
listeners of its event with `toListener`, and a listener points to the places that publish
its event with `toPublisher`. Both directions use the same matching rules.

```jsonc
// Parameters
{ "textDocument": { "uri": "file:///.../OrderService.java" } }
// Result
{
  "markers": [
    {
      "range": { "start": { "line": 12, "character": 18 }, "end": { "line": 12, "character": 30 } },
      "name": "publishEvent",
      "direction": "toListener",        // or "toPublisher"
      "targets": [
        {
          "location": {
            "uri": "file:///.../OrderMail.java",
            "range": { "start": { "line": 8, "character": 9 }, "end": { "line": 8, "character": 17 } }
          },
          "label": "OrderMail.onPlaced"
        }
      ]
    }
  ]
}
```

- `range` covers `publishEvent`, or the listener's method or class name. Target ranges cover
  the corresponding names. Positions use the negotiated encoding. Markers sort by range and
  direction, targets by URI and range. A marker always has targets. When there are no
  matches, the server omits the marker.
- A publisher is a call to `ApplicationEventPublisher.publishEvent` on that type or a subtype
  such as `ApplicationContext`, or a method reference to it. The event type is the static
  type of the argument. A listener method's return value is published too, as Spring does:
  arrays and collections by element, `CompletionStage` and reactive publishers by result.
  Such a method has a marker in both directions. `@Async` listeners publish only the result of
  a future. Calls on a Mockito call such as `verify(publisher)` are not publishers.
- A listener is a method annotated with `@EventListener` or `@TransactionalEventListener`,
  directly or through a composed annotation (`@AliasFor` included), a class that implements
  `ApplicationListener<E>`, or a `@Bean` method that returns `ApplicationListener<E>`. The
  annotation's `classes` or `value` takes precedence over the method parameter. A class that
  inherits `onApplicationEvent` from a generic superclass is marked on its name.
- A listener matches when the event type is assignable to the type it listens for. The type
  arguments of the event count only if Spring can see them at run time: its class implements
  `ResolvableTypeProvider`, or its static type is an interface or an abstract class. An object that is not an `ApplicationEvent` also matches as
  `PayloadApplicationEvent<T>`.
- Types that cannot be resolved match nothing. Raw `ApplicationListener`,
  `SmartApplicationListener` and `GenericApplicationListener` decide at run time and have no
  markers. Listeners passed to `addApplicationListener` or `addListeners` as lambdas are
  outside this analysis, as are library classes and Kotlin.
- Both files must belong to modules that some module depends on together, and publishers in
  main sources don't point to listeners in test sources. `condition`, profiles and whether
  the listener's class is registered as a bean are not considered.
- Requests wait for project import and support `$/cancelRequest`. A workspace change
  that interrupts a request produces `ContentModified`.

For refreshes, declare `"java-analyzer/springEventMarkersChanged": true` in the client's
`initialize.capabilities.experimental`. The server then sends
`java-analyzer/springEventMarkersChanged` with an empty object after Java or build-file
changes or project import. Updates within about 300 milliseconds are batched into one
notification.

### `java-analyzer/springConfigAssociations`

Return the Spring configuration associations of one open file in both directions. A
configuration file (`application*.properties` / `.yml`) returns `keys`: each key with
the `@ConfigurationProperties` member or metadata that declares it and the Java code
that reads it. A Java file returns `uses`: each `@Value`, `Environment` lookup or
`@ConditionalOnProperty` name with the configuration files that define it.

```jsonc
// Parameters
{ "textDocument": { "uri": "file:///.../application.properties" } }
// Result for a configuration file
{
  "keys": [
    {
      "key": "server.port",
      "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 11 } },
      "value": "8080",
      "profile": null,
      "metadata": { "type": "java.lang.Integer", "default": "8080", "description": "Server HTTP port.", "deprecated": false },
      "declarations": [
        {
          "location": { "uri": "file:///.../ServerProperties.java", "range": { /* name range */ } },
          "kind": "configurationProperties",   // or "metadata"
          "label": "ServerProperties.port"
        }
      ],
      "uses": [
        {
          "location": { "uri": "file:///.../SmsService.java", "range": { /* key range */ } },
          "kind": "value",                     // "value" | "environment" | "conditionalOnProperty"
          "label": "SmsService.apiKey"
        }
      ]
    }
  ],
  "uses": [],
  "complete": true
}
```

- Keys use Spring's relaxed binding: `app.max-size`, `app.maxSize` and
  `APP_MAX_SIZE` are the same key. A placeholder default (`${app.port:8080}`) is not
  part of the key. `profile` is the `dev` of `application-dev.yml`; the default file
  has `null`.
- `metadata` is `null` for keys no metadata or `@ConfigurationProperties` class
  describes. `declarations` entries without a `location` come from
  `spring-configuration-metadata.json` only.
- For a Java file the shape is `uses`: `key`, `range`, `kind`, `metadata`, the
  binding `declarations`, and `definitions` (configuration files that set the key,
  with `value` and `profile`). The arrays that do not apply are empty.
- `complete` is `false` when the answer depends on dependency metadata or library
  sources that are not attached. Workspace sources are always complete.
- Results are in document order. Targets are deduplicated by location and sorted by
  URI and range. Requests wait for project import, support `$/cancelRequest` and
  produce `ContentModified` when a workspace change interrupts them.
- There is no warmup request: after project import the server loads the Spring
  metadata in the background when the workspace has Spring configuration, so the
  first request finds warm caches.

To refresh visible files after a Java, build or configuration file edit or after
project import, declare `"java-analyzer/springConfigAssociationsChanged": true` in the
client's `initialize.capabilities.experimental`. The server then sends
`java-analyzer/springConfigAssociationsChanged` with an empty object. Updates within
about 300 milliseconds are batched into one notification.

### `java-analyzer/extractInterfaceInfo` and `java-analyzer/extractInterface`

Clients with refactoring dialogs can use these requests to inspect candidates and compute
an edit. Each request uses the current document independently.

```jsonc
// Parameters: position on a top-level class, enum or record name
{ "textDocument": { "uri": "file:///w/src/app/MainImpl.java" }, "position": { "line": 1, "character": 16 } }
// Result: suggested name, extractable members and available packages
{
  "interfaceName": "Main",
  "members": [{ "name": "hello", "typeName": "void", "parameters": [], "handleIdentifier": "hello()" }],
  "packages": ["app"]
}
```

Send the same position to `extractInterface` along with `name`, optional `package`,
and the selected `members` as the returned handle identifiers. An empty member list
selects all supported members. The interface is created in the class's package, which
is also the default. Requests for another package return a problem with severity `error`.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/MainImpl.java" },
  "position": { "line": 1, "character": 16 },
  "name": "Main",
  "package": "app",
  "members": ["hello()"]
}
```

The response's `edit` is an LSP `WorkspaceEdit` and uses `CreateFile` followed by
`TextDocumentEdit` for the interface. The client must advertise the `create` option in
`capabilities.workspace.workspaceEdit.resourceOperations`. Problems have severity
`error` or `warning` and may have a `location`. Blocking problems return a null edit.
The edit request computes the refactoring against the current document.

### `java-analyzer/changeSignatureInfo` and `java-analyzer/changeSignature`

Use the information request to populate a method or constructor refactoring dialog. The
edit request works independently of the information request.

```jsonc
// Parameters: position on the method or constructor header
{ "textDocument": { "uri": "file:///w/src/app/Shape.java" }, "position": { "line": 4, "character": 18 } }
// Result: current signature, or null outside a declaration header
{
  "isConstructor": false,
  "modifier": "public",              // public | protected | private | ""
  "returnType": "void",              // Empty for constructors
  "methodName": "scale",             // Class name for constructors
  "parameters": [
    { "name": "label", "type": "String" },
    { "name": "args", "type": "Object..." }
  ],
  "exceptions": ["java.io.IOException"]
}
```

Send the position and new signature to `changeSignature`. Include `defaultValue` only
on newly added parameters. The server matches existing parameters by name and then
position.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Shape.java" },
  "position": { "line": 4, "character": 18 },
  "isConstructor": false,
  "modifier": "public",
  "returnType": "void",
  "methodName": "scale",
  "parameters": [
    { "name": "label", "type": "String" },
    { "name": "round", "type": "boolean", "defaultValue": "false" }
  ],
  "exceptions": ["java.io.IOException"]
}
```

The response contains an LSP `WorkspaceEdit` and problems in the Extract Interface
format. A new parameter at a call site receives the supplied `defaultValue`, an in-scope
variable of the same name and a compatible type, or the language default such as
`null`, `0` or `false`, in that order. The edit updates the override chain, calls including
`super(...)`, `this(...)` and `new`, enum constant arguments, implicit `super()` calls
in declared constructors, affected lambdas, and Javadoc `@param` and link references.
When a method becomes non-generic, explicit type arguments are removed at call sites.

The server returns only errors if the edit would drop an argument with side effects or
reorder side effects, invalidate a method reference, leave explicit type arguments
incompatible with a still-generic method, or require arguments for an implicit
`super()` in a subclass that declares no constructor. After adding a checked exception,
update callers with `try` or `throws` as needed.

### `java-analyzer/invertBooleanInfo` and `java-analyzer/invertBoolean`

Invert Boolean renames a boolean local variable, parameter, field or method and inverts its
meaning. The information request returns null when the position is not on one of them.

```jsonc
// Parameters: position on the declaration or on a use
{ "textDocument": { "uri": "file:///w/src/app/Door.java" }, "position": { "line": 2, "character": 20 } }
// Result
{
  "kind": "field",                   // local | parameter | field | method
  "name": "locked",
  "suggestedName": "notLocked",      // isReady -> isNotReady, notReady -> ready
  "problems": []                     // Uses that cannot be rewritten, computed with suggestedName
}
```

Send the same position to `invertBoolean` along with `newName`.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Door.java" },
  "position": { "line": 2, "character": 20 },
  "newName": "unlocked"
}
```

The response contains an LSP `WorkspaceEdit` and problems in the Extract Interface format.
The edit renames the symbol like `textDocument/rename` and negates every value it receives:
the initializer, assigned values, the returned values of the method and of its overrides, and
the arguments of every call for a parameter. A field without an initializer gets `= true`.
`true` and `false` are swapped, comparisons are flipped, and a read `x` becomes `!y` while
`!x` becomes `y`, so no double negation is produced. Compound assignments (`&=`, `|=`, `^=`),
assignments whose value is used, method references, record components, fields with Lombok
accessors and parameters of overriding, overridden or varargs methods are reported as errors
with a null edit. An invalid identifier, a name clash or the unchanged name is also an error.

### `java-analyzer/introduceParameterObjectInfo` and `java-analyzer/introduceParameterObject`

Introduce Parameter Object moves some parameters of a method or constructor into a new record or
class. The information request returns null when the position is not on a method or constructor
declaration with parameters.

```jsonc
// Parameters: position on the declaration
{ "textDocument": { "uri": "file:///w/src/app/Shop.java" }, "position": { "line": 2, "character": 20 } }
// Result
{
  "isConstructor": false,
  "methodName": "charge",
  "parameters": [                    // all parameters; varargs end with "..." and cannot be moved
    { "name": "customer", "type": "String" },
    { "name": "amount", "type": "int" }
  ],
  "suggestedClassName": "ChargeParameter",
  "suggestedParameterName": "chargeParameter",
  "package": "app",                  // the package of the method, the only one supported
  "problems": []                     // Errors for the suggested name and every movable parameter
}
```

Send the same position to `introduceParameterObject` along with the choices.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Shop.java" },
  "position": { "line": 2, "character": 20 },
  "parameters": ["amount", "currency"],   // become the components, in declaration order
  "className": "ChargeParameter",
  "package": "app",                       // optional, must be the package of the method
  "kind": "record",                       // record | class
  "parameterName": "charge"               // optional, defaults to the class name in lower camel case
}
```

The response contains an LSP `WorkspaceEdit` (with a file creation for the new class) and
problems in the Extract Interface format. The edit builds on the change signature engine: the
selected parameters are replaced by one parameter at the position of the first of them, every
call (including `this(...)`, `super(...)`, `new` and enum constants) passes `new ChargeParameter(a, b)`
for the matching arguments, calls in other packages get the import, and `@param` tags follow.
In the body, a read of a moved parameter becomes `charge.amount()` for a record and
`charge.getAmount()` (`isAmount()` for `boolean`) for a class. The class is `public`, in its own
file beside the method, with the imports the parameter types need. A class gets private final
fields, a constructor and getters. Errors come with a null edit: see `docs/limitations.md`.

### `java-analyzer/extractSuperclassInfo` and `java-analyzer/extractSuperclass`

Extract Superclass creates a new superclass file and updates the source class to extend it.
Both methods are advertised in `capabilities.experimental`. These are server requests for
editor integrations; they do not provide a dialog on their own. The information request
takes a document and position on the source class or member, and returns null when there is
no eligible source class.

```jsonc
// Parameters
{ "textDocument": { "uri": "file:///w/src/app/Dog.java" }, "position": { "line": 1, "character": 13 } }
// Result
{
  "className": "Dog",
  "suggestedName": "DogBase",
  "package": "app",
  "members": [
    { "id": "method:bark()", "label": "bark() : int", "kind": "method", "selected": false, "abstractable": true },
    { "id": "method:wag()", "label": "wag() : int", "kind": "method", "selected": false, "abstractable": true }
  ],
  "problems": []
}
```

Send the same position to `extractSuperclass` with the new name and the selected member IDs
from the information request. Selected methods listed in `abstractMembers` get an abstract
declaration in the superclass and keep their implementation in the source class. The other
selected members move to the superclass.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 1, "character": 13 },
  "name": "Animal",
  "package": "app",                       // Optional; must match the source package.
  "members": ["method:bark()", "method:wag()"],
  "abstractMembers": ["method:bark()"]    // Optional subset of members, with abstractable: true.
}
```

The edit request uses the current source and does not depend on server-side dialog state.
It supports top-level classes, their directly declared methods and single-declarator fields,
and creates the superclass in the same package. The server can refuse selections that would
change member bindings, constructor calls or initialization. The response contains an LSP
`WorkspaceEdit` and problems in the Extract Interface format.
Clients must advertise `workspace.workspaceEdit.documentChanges` and include `create` in
`workspace.workspaceEdit.resourceOperations`. The workspace edit creates and populates the
new file before editing the source class. Unsupported choices return problems and a null
edit, with no change to the workspace.

### `java-analyzer/pullUpInfo`, `java-analyzer/pullUp`, `java-analyzer/pushDownInfo` and `java-analyzer/pushDown`

The pull-up and push-down refactorings use the same stateless information and edit
formats. Send a text document and position on the class or member to the information
request.

```jsonc
{
  "className": "Dog",
  "targets": [
    { "id": "app.Animal", "name": "Animal", "qualifiedName": "app.Animal", "interface": false },
    { "id": "app.Speaker", "name": "Speaker", "qualifiedName": "app.Speaker", "interface": true }
  ],
  "members": [
    { "id": "field:tail", "label": "tail : int", "kind": "field", "selected": false, "abstractable": false },
    { "id": "method:bark()", "label": "bark() : String", "kind": "method", "selected": true, "abstractable": true }
  ]
}
```

The member at the cursor has `selected: true`. `abstractable` indicates whether pull-up
can declare the method abstract in the target, or push-down can leave an abstract
declaration in the base class. Targets come from workspace source. Push-down lists
direct subclasses.

Send the selected member IDs to the edit request.

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 1, "character": 13 },
  "target": "app.Animal",                 // For pullUp only
  "members": [{ "id": "method:bark()", "makeAbstract": false }]
}
```

The response uses the same `WorkspaceEdit` and problem format as Extract Interface.
When pull-up moves a method body it also moves members of the class used by the body,
recursively. Uses of members from an intermediate class can block the move. Pulling a
method up to an interface or setting `makeAbstract` leaves its implementation in the
subclass and adds an abstract declaration to the target. Push-down copies selected
members into each direct subclass and removes them from the base class. With
`makeAbstract`, it keeps an abstract declaration and marks the base class abstract.
Uses that would fail after push-down produce warnings with locations alongside the edit.

### `java-analyzer/moveInfo` and `java-analyzer/move`

Clients with a Move (F6) dialog use these requests. Both are declared in
`capabilities.experimental`; the server is stateless and `move` recomputes against the
current document, so it does not depend on `moveInfo` having been called. It supports
moving a type, a static member, a file to another package, and an instance method to a
field or parameter of its declaring class.

Send a position on the element (its declaration or a reference) to `moveInfo`. The
result contains only destinations the server can derive locally; it does not enumerate
the workspace.

```jsonc
{
  "kind": "instanceMethod",       // type | staticMember | instanceMethod
  "label": "app.Dog.m(int)",      // Qualified name for a type; app.Dog.bark(int) for a member
  "topLevel": false,              // The file's primary top-level type; false for secondary/nested types and members
  "destinations": [
    { "kind": "field", "id": "field:target", "name": "target" },
    { "kind": "parameter", "id": "parameter:b", "name": "b" }
  ]
}
```

A type gets a `newFile` destination unless it is already the file's only top-level type
with its own file name. A static member's `destinations` is always empty; an instance
method gets the declaring class's instance fields and its own parameters whose types are
non-generic source classes, and an empty array when there are none; `moveInfo` still
returns a result. The client fills a class destination by searching with
`workspace/symbol` and sends the qualified class name. A package destination is a
dotted package name typed by the user, which may not exist yet. `moveInfo` never returns
`class` or `package` entries. The client uses `topLevel` to decide whether to offer
"Move to Package"; it is true only for the file's primary top-level type, the one named
after the file or the only top-level type in it.

Send the position, the element kind (required as a check) and the selected destination
to `move`:

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 4, "character": 16 },
  "kind": "type",
  "destination": { "kind": "newFile", "id": "newFile", "name": "Dog" }
}
```

Destination kinds are `class` (`id` is the qualified class name, `name` is empty),
`package` (`id` is the dotted package name, empty for the default package, `name` is
empty) and `newFile` (`id` is `newFile`, `name` is the new file name without `.java`),
plus `field` / `parameter` for instance methods (`id` is `field:<field name>` or
`parameter:<parameter name>`, `name` is empty). `kind` must match the element at the
caret, otherwise the response is an error. An instance method can only choose
`field` / `parameter`; other destination kinds return an error. A `newFile` name must be
a valid Java identifier and must not collide with a type in the package or a file in the
directory; when the file is renamed, the type must not be public or used from another
package, and the declaration stays package-private. Moving a type into another class
adds it as a nested type, and a static member as a static member. Moving a type to
itself or a descendant, an enum or annotation, a generic destination, or a destination
with a name conflict is refused. An instance method moves to a field or parameter of the
target type, adding a parameter of the source type for the original receiver when
needed; unreachable targets, overriding or recursive methods and similar cases are
refused.

The result's `edit` is an LSP `WorkspaceEdit`; `problems` uses the Extract Interface
format. A package move reuses the file-move logic and adds a `RenameFile` operation, so
the client must advertise `rename` in
`capabilities.workspace.workspaceEdit.resourceOperations`. A new file uses `CreateFile`
followed by `TextDocumentEdit` and requires `create`; without the resource operation
the response contains only an error. The dialog's package move refuses fully-qualified
references to the moved file's types, package-private types used from other files, and
uses from other files when moving into the default package; it returns an error when a
move cannot be rewritten safely. Users of `import old.*` receive an explicit import of
the new class. The editor's `workspace/willRenameFiles` applies the same package and
import rewrites without those checks, because the client moves the file regardless; it
is best-effort and can leave a fully-qualified reference unchanged.

References are rewritten in the same edit: static member qualifiers and static imports,
type qualifiers, and instance-method receivers and arguments (the target field or
parameter). Unreachable destinations, synchronized methods and other refusal reasons,
plus uses that cannot be rewritten safely, are returned as warnings with locations.

### `java-analyzer/findUsages`

Semantic Find Usages for clients that need more than `textDocument/references`. It is
declared in `capabilities.experimental`; `textDocument/references` keeps its plain
`Location` output. Send a position on a symbol, optionally a scope and the declaration
flag:

```jsonc
{
  "textDocument": { "uri": "file:///w/src/app/Dog.java" },
  "position": { "line": 4, "character": 16 },
  "scope": "sources",              // "sources" | "all"; default "sources"
  "includeDeclaration": false
}
```

The result lists every usage with its location, how the target is accessed and which
member the usage goes through:

```jsonc
{
  "usages": [
    {
      "location": { "uri": "file:///w/src/app/Main.java", "range": { /* LSP Range */ } },
      "access": "read",            // read | write | readWrite | unknown
      "kind": "field",             // field | getter | setter | builder | method | type | unknown
      "declaration": false
    }
  ],
  "complete": true                 // false when unopened library sources may hold more
}
```

A simple field assignment is `write`; a compound assignment and `++` / `--` are
`readWrite`; an ordinary use is `read`; method references and declarations are
`unknown`. Getter calls are `read`; setter, builder and wither calls are `write`. A
field query groups the field with its Lombok accessors and builder methods, and a
record component with its accessor, so `kind` tells them apart. `scope: "sources"`
searches workspace sources only; `"all"` also searches the dependencies. A position
without a resolvable symbol returns `null`.

A server that declares `java-analyzer/findUsagesInLibraries` in
`capabilities.experimental` searches every dependency on the class path for a symbol that
lives in a dependency, not only the library sources the client has open. It looks for
the library classes whose bytecode mentions the symbol (and, for a member, the type that
declares it or one of its subtypes), reads their source from the attached sources jar
or decompiles them, searches them, and unloads them again. The client sends no
`didOpen` / `didClose` for them, and no diagnostics are published for them. JDK classes
and directories of compiled workspace output are not searched. Constants the compiler
inlines (`static final` primitives and strings) leave no reference in bytecode, so uses
of those are not found. `complete` is `false` when more than 2000 library classes match
and the rest were skipped. Without that capability `"all"` only covers the library
sources that are open, and `complete` is `false` for dependency symbols.

## Debugging

`java-analyzer dap` runs a Debug Adapter Protocol (DAP) adapter over standard input
and output. It connects directly to the target JVM over JDWP.

Build the project before launching, for example with `mvn compile`, `mvn test-compile`
or `gradle classes`. If you compile with `javac` directly, use `-g` to include local
variable information.

The adapter supports line, conditional, hit-count and exception breakpoints and logpoints.
Breakpoints can wait for class loading or move to the next executable line. Hit conditions
include `5`, `>= 5` and `% 5`. A logpoint interpolates expressions inside braces. A line
breakpoint suspends every thread by default; with the extension field
`"suspendPolicy": "thread"` it suspends only the thread that hit it (`allThreadsStopped:
false`), other threads keep running, and stepping or continuing that thread leaves the rest
alone. The
adapter supports continue, step over, step in, step out and pause, with source for
workspace files, files where breakpoints were set, and `-sources.jar` archives beside class
path jars (`sourceReference` for archive entries). A library class without a sources archive
is decompiled from its class file; its frames point at the declaration of the method, not at
the statement. A sources jar that appears during the session is used from the next
`stackTrace` request on. Stack frame names include the fully
qualified class name. It shows threads, stack frames, locals, `this`, static and instance
fields, arrays, and string and boxed values. You can set variables from an expression.

Watches, the debug console, conditional breakpoints and logpoints share an expression
evaluator. It supports the following Java constructs.

- Locals, fields of `this` or an enclosing instance such as `Outer.this`, static fields,
  field chains, array access and length, and class literals. Names resolve through the
  source file's imports, package and `java.lang`. Evaluation can load classes in the JVM.
- Instance methods with runtime dispatch, static methods, `super.m()` and statically
  imported methods. Runtime argument types drive overload selection, including boxing
  and varargs.
- New objects and arrays, such as `new int[3]` or `new String[] {"a"}`.
- Arithmetic, bitwise and shift operators, comparisons, short-circuit operators, ternaries,
  casts and `instanceof`. String concatenation calls an object's `toString()` and converts
  null references to `"null"`. The evaluator compares two strings by content for `==`.

Method calls resume just the stopped thread and suppress breakpoints within the call.
Thrown exceptions produce an evaluation error with the exception type and message.
The adapter attempts to abort a call after five seconds. Invocations require a thread
stopped by a breakpoint, step or exception. A manually paused thread supports read-only
evaluation. Hover evaluation avoids method calls and object creation. Lambdas, method
references and anonymous classes are unsupported, and so are assignment, increment and
decrement outside a code fragment.

Watches and the debug console also run code fragments, such as
`int s = 0; for (int n : nums) { s += n; } s`:

- Fragments can use local variable declarations, blocks, `if`, `for`, `while`, `do`, `break`,
  `continue`, `return` and expression statements. Other statements, labels, lambdas and
  pattern variables are rejected before anything runs. Array creation needs every length.
- A fragment's variables exist only for that evaluation and hide locals of the frame with the
  same name. Assignment, `++` and `--` work on these variables only, not on the frame's locals,
  fields or array elements.
- The result is the value of `return` or of the last statement. The semicolon after a last
  expression is optional.
- Types are checked while the fragment runs, not up front: a type error is reported when its
  statement is reached. Generic types are not known at run time, so `var` gets `Object` from
  `list.get(0)` or a loop over a `List<String>`; declare the type when it matters.
- The whole fragment has five seconds. If it fails or times out partway, the effects of methods
  it already called remain.

Hover, breakpoint conditions and logpoints accept a single expression.

The DAP `completions` request supports the evaluation input, watches and debug console.
After typing `.`, it can show fields and methods for a value, static members and nested
types for a type, or loaded types and subpackages for a package. Other completions include
locals, parameters, members of `this` and enclosing instances, visible types and keywords.
Completion does not invoke methods. It uses the declared return type for a receiver
like `a.b().`.

### Launch arguments

| Argument | Description |
|---|---|
| `mainClass` | Required fully qualified main class. Use `module/main.class` to launch a JPMS module with `-m`. |
| `projectRoot` | Root for project import and source lookup. Falls back to `cwd`, then the adapter's working directory. |
| `cwd` | JVM working directory. Defaults to the project root. |
| `classPaths` | Array of class path entries. By default the adapter uses existing compilation outputs and dependency jars for the module containing the main class, including test outputs for a test main class. When only `modulePaths` is supplied, the class path is empty. See below for long paths. |
| `modulePaths` | Array of module path entries, passed as `--module-path`. |
| `vmArgs` | JVM arguments as an array or a whitespace-separated string with quoting. If the project declares an encoding and `-Dfile.encoding` is absent, the adapter sets it for the main class's module. It also defaults the `stdout.encoding`, `stderr.encoding`, `sun.stdout.encoding` and `sun.stderr.encoding` system properties to UTF-8 unless supplied. |
| `args` | Application arguments as an array or string. |
| `env` | Environment variables as an object. A `null` value removes the variable. |
| `javaExec` | Java executable. Defaults to Java from the selected project JDK or available system Java. |
| `console` | `internalConsole` by default, with output forwarded as DAP events and no standard input. `integratedTerminal` and `externalTerminal` use `runInTerminal` if the client advertises `supportsRunInTerminalRequest`. Input and output then go through that terminal. Otherwise the adapter uses the internal console. |
| `shortenCommandLine` | How the class path reaches `java`, as in java-debug: `none` keeps it on the command line, `jarmanifest` writes a temporary jar with the manifest's `Class-Path`, `argfile` a temporary `@argfile` (JDK 9 and later). A chosen method applies whatever the length. Omitted or `auto`: see below. |
| `sourcePaths` | Array of additional source directories for stack frames. |
| `stepFilters` | Array of additional JDWP class exclusion patterns for stepping, beyond `java.*`, `javax.*`, `jdk.*`, `sun.*` and `com.sun.*`. Each pattern is nonempty and permits at most one `*` at the start or end. Invalid patterns fail the launch. |
| `skipSynthetics` | Defaults to `false`. When enabled, stepping skips synthetic methods such as bridge methods unless the step started in one. |
| `jdkHome` | JDK used for project import and, without `javaExec`, launch. Corresponds to the server's `jdkHome`. |
| `mavenSettings` | Maven settings file override, equivalent to server option `maven.settings`. |
| `mavenLocalRepository` | Local Maven repository override, equivalent to server option `maven.localRepository`. |
| `mavenProfiles` | Array of Maven profiles, equivalent to server option `maven.profiles`. |

By default the class path moves off the command line only when the command line would exceed
the platform's limit (32,000 characters on Windows, 120,000 elsewhere). JDK 9 and later use a
temporary `@argfile`. Earlier JDKs use a temporary jar with the manifest's `Class-Path`, so the
debuggee's `java.class.path` contains only that jar, and on JDK 8 `classpath*:` scans of a package
root (`ClassLoader.getResources("")`) don't see the jars it lists.

The adapter runs in its own process. It reads `java-analyzer.toml` and accepts editor
settings through the launch or attach arguments. Project `[jdk]` and `[maven]` settings
take precedence over the corresponding arguments. VS Code fills missing `jdkHome`,
`mavenSettings`, `mavenLocalRepository` and `mavenProfiles` from the extension's settings.

Disconnecting from a launched JVM terminates it by default. Use
`terminateDebuggee: false` to request detachment instead.

### Hot swap with `redefineClasses`

Recompile the project, then use the custom `redefineClasses` request to reload changed
classes in the running JVM. The adapter advertises `supportsRedefineClasses: true`
in its `initialize` response.

- With no arguments, the adapter scans the session's output directories for class files
  changed since launch, attach or the previous hot swap. For launches it uses directories
  on the class and module paths. For attaches it uses project model outputs. Specify
  `outputDirs` to scan other directories or `classFiles` to supply exact files.
- Reloading affects classes already loaded, including nested and anonymous classes.
  Changed files for classes yet to load are counted in `notLoaded`.
- `classes` contains records with `name`, `file`, and `status` of `redefined` or
  `failed`. Failures can include a `message` and also produce an `output` event.
  Hot swap generally allows method body changes. Adding or removing members or
  changing supertypes or modifiers requires restarting the program. A failed class
  can coexist with successful replacements in the same request.
- Breakpoints are rebound, with `breakpoint` events updating their status. Active
  calls finish using the old code, and later calls use the new version.

In VS Code use **java-analyzer: Hot Swap Changed Classes**, also available from the
debug toolbar. In nvim-dap, send
`require("dap").session():request("redefineClasses", {}, function(err, result) ... end)`.

### Exception breakpoints

The adapter advertises `supportsExceptionOptions: true`. In addition to the global
`caught` and `uncaught` filters, `setExceptionBreakpoints` accepts standard DAP
`exceptionOptions` for filtering by class in the JVM.

```jsonc
{
  "filters": [],
  "exceptionOptions": [
    {
      "path": [{ "names": ["com.example.AppException", "java.lang.IllegalStateException"] }],
      "breakMode": "always"
    }
  ]
}
```

| Field | Description |
|---|---|
| `path` | Put fully qualified names in `path[].names` and use `$` for nested classes, as in `com.example.Outer$AppException`. An absent or empty path matches all exceptions. JDWP includes subclasses automatically. `negate: true` is unsupported. |
| `breakMode` | `always` stops on caught and uncaught exceptions, `unhandled` and `userUnhandled` stop on uncaught exceptions, and `never` does not stop. |

A class that is already loaded gets a verified breakpoint immediately. A class awaiting
load is reported with `verified: false` and `reason: "pending"`. When it loads, the
adapter sends a `breakpoint` event. Each request gives the complete desired filter and
option set. The adapter removes obsolete requests and preserves unchanged requests.

### Attach arguments

Start the target JVM with JDWP enabled. For example, on JDK 9 or later:

```sh
java -agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:5005 -cp out com.example.Main
```

| Argument | Description |
|---|---|
| `hostName` | Target JVM host. Defaults to `localhost`. |
| `port` | Required JDWP port, as a number or a string. |
| `projectRoot` | Root for project import and source lookup. Falls back to `cwd`, then the adapter's working directory. |
| `sourcePaths` | Additional source directories. |
| `stepFilters`, `skipSynthetics` | Same as launch. Invalid patterns fail the attach request. |
| `timeout` | Connection timeout in milliseconds. Defaults to 10,000. |
| `jdkHome`, `mavenSettings`, `mavenLocalRepository`, `mavenProfiles` | Same as launch, used for project and source lookup. |

Disconnecting leaves an attached JVM running by default. Send
`terminateDebuggee: true` to terminate it.

### Neovim with nvim-dap

```lua
local dap = require("dap")

dap.adapters.java = {
  type = "executable",
  command = "java-analyzer",
  args = { "dap" },
}

dap.configurations.java = {
  {
    type = "java",
    request = "launch",
    name = "Launch main class",
    mainClass = function()
      return vim.fn.input("Main class: ", "com.example.Main")
    end,
    projectRoot = "${workspaceFolder}",
    -- classPaths = { "${workspaceFolder}/target/classes" },
    -- vmArgs = "-Xmx512m",
    -- args = { "--verbose" },
  },
  {
    type = "java",
    request = "attach",
    name = "Attach to port 5005",
    hostName = "127.0.0.1",
    port = 5005,
    projectRoot = "${workspaceFolder}",
  },
}
```

### Helix debugger

```toml
# ~/.config/helix/languages.toml
[[language]]
name = "java"
language-servers = ["java-analyzer"]

[language.debugger]
name = "java-analyzer"
transport = "stdio"
command = "java-analyzer"
args = ["dap"]

[[language.debugger.templates]]
name = "launch"
request = "launch"
completion = [{ name = "main class", completion = "_" }]
args = { mainClass = "{0}", projectRoot = "." }

[[language.debugger.templates]]
name = "attach"
request = "attach"
completion = [{ name = "port", completion = "_", default = "5005" }]
args = { hostName = "127.0.0.1", port = "{0}", projectRoot = "." }
```

Run `:debug-start launch` or open the debug menu with Space then `G`.
See [Helix commands](https://docs.helix-editor.com/commands.html#debug-start).

### Zed debugger

Register a debug adapter in a Zed extension. Have its `get_dap_binary` launch
`java-analyzer` with the `dap` argument, then add a configuration under
`.zed/debug.json`. See the [Zed debugger extension guide](https://zed.dev/docs/extensions/debugger-extensions)
and [debug task configuration](https://zed.dev/docs/debugger#configuration).

```json
[
  {
    "label": "Launch Main",
    "adapter": "java-analyzer",
    "request": "launch",
    "mainClass": "com.example.Main",
    "projectRoot": "$ZED_WORKTREE_ROOT"
  }
]
```

## Troubleshooting

- Logs go to standard error. Set `JA_LOG=info` or `JA_LOG=java_analyzer=debug` for
  the language server. For the debugger use `JA_LOG=dap=debug`. The adapter logs the
  JVM command at info level.
- Use `java-analyzer analysis-stats <project-directory>` to import a project without an
  editor and see its detected build system, JDK, dependency count and import issues.
- Use `java-analyzer classpath <project-directory> [module]` to list each module's source
  roots and dependencies in class path order, with the jar each one resolved to. When a
  class exists in several places, the first one in this order is used.
- If standard-library types do not resolve, ensure a JDK is discoverable or set
  `JAVA_HOME` or `jdkHome`.
