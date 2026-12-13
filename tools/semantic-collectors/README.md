# Semantic collection

`rift-collect` runs a collector over an admitted inventory of UTF-8 sources. It emits one JSON line per selected source and category. Each line names the producer, its implementation and context revisions, the canonical source unit, the captured source state and the original observations. Compiler-bound batches carry occurrences and unresolved physical observations; inspection gaps produce operator tracing warnings.

The Python collector uses the standard library AST. It records explicit calls, including repeated and module-level occurrences. The JavaScript collector uses TypeScript 5.9.3 for JavaScript, JSX, TypeScript and TSX. It also records same-source signature declarations as candidates. Both parse target source without executing it and report unsupported coverage for categories other than calls. The JVM compiler collector records calls, references and imports in Java and Kotlin.

## Run and rerun

Build the collector runner with `cargo build --locked -p rift-collect`. Create a manifest with a stable producer ID and lowercase SHA-256 digests for its implementation and context. Use the implementation digest for the collector and adapter code. Use the context digest for engine and runtime versions, compiler options, and other inputs outside the admitted inventory. Change the corresponding digest when one of those inputs changes.

Run Python with `rift-collect collect sources.json checkpoints.sqlite -- python3 -B -S tools/semantic-collectors/python.py`.

For JavaScript, use a JavaScript or TypeScript source and a distinct producer ID. Pass `node tools/semantic-collectors/javascript.mjs /path/to/typescript/lib/typescript.js` after `--`. Include the engine and runtime in the context digest.

The manifest resolves `path` relative to its own directory. The collector uses `filename` to select parser behavior and `unit` to identify the source. Set `"selected": false` on a dependency that collectors can read without collecting its own batch.

Repeat the command with the same database. The runner reuses a checkpoint when the producer, context, category, selected source and supporting source witnesses match. A read of a missing unit is also a witness. Adding that unit invalidates the dependent batch. Removing a unit from the selection removes it from subsequent output. Complete batches commit independently. A restart after failure reuses them. A partial batch remains due, and the CLI exits with status 2 after returning its output. Other failures exit with status 1.

Use a separate database for each collection. A new database has a 1 GiB page limit. The runner accepts up to 20,000 sources, 128 MiB of total source text and 1 MiB per source. It admits up to 16,384 observations and 512 supporting units per batch. The stdio runner gives each request 30 seconds. A complete batch establishes coverage of the selected source and category. A candidate does not establish runtime dispatch.

## Run the JVM compiler collector

The Java collector uses the JDK compiler tree API. The Kotlin collector uses K2 from Kotlin
2.5.0-RC2. Both resolve names and overloads against the admitted source and the compiler
classpath. A target has an anchor only when the compiler reports a declaration range in an
admitted source.

Set `JAVA_HOME` to JDK 25, `KOTLIN_HOME` to Kotlin 2.5.0-RC2 and `GSON_JAR` to Gson 2.13.2.

Use the standard JAR file system when building and running the Kotlin collector. The Kotlin
worker requires the JVM to deny legacy unsafe memory access and exclude `jdk.unsupported`.

Run these commands from the repository root to build the collector.

```sh
build=$(mktemp -d "${TMPDIR:-/tmp}/rift-jvm.XXXXXXXX")
mkdir "$build/classes"
sources=tools/semantic-collectors/jvm
jvm_modules=--limit-modules=java.se,jdk.compiler,jdk.zipfs,jdk.management
jvm_memory_access=--sun-misc-unsafe-memory-access=deny
"$JAVA_HOME/bin/javac" -proc:none -cp "$GSON_JAR" -d "$build/classes" "$sources"/*.java
"$JAVA_HOME/bin/java" "$jvm_modules" "$jvm_memory_access" -Xmx768m \
  -cp "$KOTLIN_HOME/lib/*" org.jetbrains.kotlin.cli.jvm.K2JVMCompiler \
  -kotlin-home "$KOTLIN_HOME" -Xuse-fast-jar-file-system=false -Xdisable-default-scripting-plugin \
  -classpath "$KOTLIN_HOME/lib/kotlin-compiler.jar:$build/classes" \
  -d "$build/classes" "$sources/KotlinFacts.kt"
"$JAVA_HOME/bin/jar" --create --file "$build/jvm-facts.jar" \
  -C "$build/classes" . -C "$sources" META-INF
```

Pass the JVM command to `rift-collect collect`. The manifest category can be `calls`,
`references`, or `imports`.

```sh
rift-collect collect sources.json checkpoints.sqlite -- \
  "$JAVA_HOME/bin/java" "$jvm_modules" "$jvm_memory_access" -Xmx768m \
  -cp "$build/jvm-facts.jar:$GSON_JAR:$KOTLIN_HOME/lib/*" \
  JvmCollector --kotlin-home "$KOTLIN_HOME"
```

Use `--source-unit UNIT` for each supporting source in the manifest. For a build classpath, pass
one `--classpath PATH` per classes directory or JAR. Keep JPMS inputs on `--module-path PATH`
and name each root module with `--root-module NAME`. Javac resolves readability and exports
from that graph; module-path entries do not become classpath entries. For admitted source modules,
pass `--module-source UNIT=MODULE` for each source and descriptor. Descriptors retain their
module directory, so javac resolves each declaration within its selected module. The Kotlin
compiler receives the same module path and root module selection. Include the JVM collector
files in the implementation digest. Include the Gson JAR, JDK and Kotlin versions, classpath contents,
supporting unit names and compiler options in the context digest.

For a trusted Gradle JVM build, add `--gradle-root /path/to/project` before `--`. The runner uses
the project's wrapper or `gradle` on `PATH` and gives the context export three minutes. Set
`JAVA_HOME` for Gradle. You can use a different JDK in the worker command after `--`.

Gradle matches admitted files to their compile tasks and supplies source set dependencies, Kotlin
opt-ins, language and JVM versions, and friend paths. Build the project first if a source depends
on generated classes, including KSP output. The collector reads existing class outputs. Gradle
dependency resolution can use the project's configured repositories during export. A selected
Java or Kotlin file must belong to one compile task.

Admitted Java and Kotlin sources from project dependencies attach to their selected class output or JAR.
The compiler first selects a binary through its classpath or module graph. Attached declarations
are indexed separately and matched by compiler member signatures within that binary. Kotlin linking requires `--kotlin-home`. K2 records emitted JVM method names and descriptors,
including `@JvmName`, file and multifile facades, and `@JvmOverloads` signatures. Emitted facade
invocations link to the admitted implementation within that selected binary. Sources
from another classifier cannot replace that selection. The Gradle export retains resolved
artifact group, name, version, extension and classifier.

`--jvm-context PATH` accepts the same compilation report from a build exporter. Each compilation supplies `task`, `selected`, `support`, `classpath`, and `artifacts`.
Each artifact supplies `binary`, admitted source units in `sources`, and its complete
`coordinate` (`group`, `name`, `version`, `extension`, `classifier`). Project class directories
can omit the coordinate. Artifact binaries must belong to that compilation's classpath.

An explicit Kotlin language version must be 2.2 or later. Gradle builds that leave the language version unset use the compiler default.

Gradle reports settings and applied scripts through its script operations, and reports catalog
reads and other configuration file lookups through its input listener. The runner retains those
paths beside its checkpoint and checks their stat identities. Source edits reuse the report;
changed build inputs or admitted source selections re-export it and advance a retained counter.
Keep worker, compiler and runtime revisions in the manifest.

The compiler reads only the selected and supporting source units, plus compiler and classpath
inputs. Java annotation processing and Kotlin scripting are disabled. Set the JVM option
`-Djava.io.tmpdir=PATH` before `JvmCollector` to choose where the collector stages sources and
compiler output. A forced stop can leave the current request's temporary directory behind.

The JVM worker emits `bindings` with its batch; the checkpoint retains both together.
Vue, Svelte and CSS build exporters supply them in the manifest. Each publication carries `unit`, canonical `source`,
`provider`, nonzero `provider_revision`, `producer`, selected `owners`, `declarations` and `claims`.
Declarations bind exact compiler ranges to candidate targets and callable scopes. Claims retain
compiler-generated calls, exports and aliases. Bindings retain module graph, artifact, classifier
or selected stylesheet build facts. Equal symbol addresses do not select declarations.
Increment `provider_revision` when resolver inputs change, including failed lookups. The checkpoint
records that counter. Output retains candidate-bound `occurrences` and unmatched physical
`unresolved` observations; inspection gaps produce operator tracing warnings.

Use `--common-source UNIT` for Kotlin common sources in the selected JVM compilation. Calls
to `expect` functions stay unresolved until compiler actualization establishes an admitted
runtime target. The target retains the actual callable range. Explicit getter and setter
calls retain their separate accessor ranges. The collector follows compiler-emitted descriptor
chains and publishes each fileless wrapper under the implementation's candidate binding.
Calls and aliases end at the selected source implementation.

Set `GRADLE_HOME` to Gradle 9.9.4 for the build-input proof. Run `just semantic-collector-test` with `JAVA_HOME`, `KOTLIN_HOME`, `GSON_JAR` and `GRADLE_HOME` set after
`npm ci --prefix tools/semantic-collectors --ignore-scripts`. The CI lint job runs this gate,
including `web.test.mjs`, `JvmResolutionTest` and `KotlinResolutionTest`.
Kotlin scripts (`.kts`) use the static analyzer.

## Use a collector from another host

Implement `rift_collect::Collector` for an in-process Rust provider. The trait takes an admitted `CollectionInput` and returns a `Batch`. The provider can read supporting units through `CollectionInput::read`. Disable the default `runtime` feature to use the model without process I/O or SQLite. Use `rift_collect::CollectionCache` when local checkpoints are required.

Python modules can export `collect(request, read_source)` and be passed after `python.py`. JavaScript modules can export `collect(ts, request, readSource)` and be passed after the TypeScript entry point. Each call to `readSource` must finish before another starts. A module may also call the built-in collector directly. JavaScript can supply an AST and checker from its own program for the exact admitted source.

`rift-collect schema` emits the request and result schemas. The stdio adapter sends `extractor/extract` using Content-Length framed JSON-RPC. A collector can issue `facts/request` with a canonical `unit` while extraction is pending. The runner returns the admitted source or `null`. A physical target must include the digest and byte range of the inspected source. The runner validates occurrence, enclosing, and target coordinates before checkpointing. Collector code runs with the privileges of the caller. Use stdout for protocol messages and stderr for diagnostics.

## Component and stylesheet builds

`web.mjs` loads the selected project's Vue, Svelte, TypeScript, PostCSS, CSS Modules,
selector parser, value parser, source-map and Tailwind compiler packages through one package
manifest. Vue and Svelte generated JavaScript and source maps establish instance targets and
fileless callable scopes. PostCSS retains authored selector and property ranges; CSS Modules
supplies exported class tokens. Its selected file loader supplies `composes` dependency exports;
selector references retain those admitted stylesheet ranges. Tailwind compiles class candidates
under the selected sheet. Runtime class expressions without an established complete value remain
unresolved; complete JSX string literals retain their original ranges.

The build selection names `id`, a positive `revision`, `producer_revision`, and `files` keyed by
admitted source unit. Each file names `language` (`vue`, `svelte`, `css`, `typescript` or
`javascript`), its component `scope`, and applicable `script`, `compiler`, `modules`,
`modulesOptions`, `imports` or `tailwind` entry unit. For CSS Modules, `imports` maps
compiler-resolved module specifiers to admitted units. A CSS Module import requires that unit's selected `modules` and
`modulesOptions`; property references retain the imported stylesheet's scope and export tokens.
Compiler options must match the served build.
Increment the revision when selected compiler options or external inputs change. Select only
changed compilation units in the source manifest; supporting sheets remain admitted with
`selected: false`. Imported stylesheet paths must belong to that inventory.

```sh
node tools/semantic-collectors/web.mjs export package.json build.json sources.json selected.json
rift-collect collect selected.json checkpoints.sqlite -- \
  node tools/semantic-collectors/web.mjs collect selected.json.facts.json
```

The worker checks input stat selectors and requests admitted dependencies so checkpoints track
stylesheet edits. Source maps retain original UTF-8 host ranges from UTF-16 compiler positions.

Run the compiler fixtures against the selected engines and built runner:

```sh
RIFT_WEB_ENGINES=/path/to/package.json RIFT_COLLECT=/path/to/rift-collect \
  node --test tools/semantic-collectors/web.test.mjs
```
