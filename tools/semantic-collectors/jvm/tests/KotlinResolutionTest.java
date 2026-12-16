import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Comparator;
import java.util.List;

public final class KotlinResolutionTest {
    private static void runtime(Path root, Path home, boolean actual) throws Exception {
        Path common = JvmResolutionTest.write(root, "Common.kt", "package sample\nexpect fun load(): Int\nfun run() = load()\n");
        String implementation = "package sample\nactual fun load(): Int = 7\n";
        Path platform = JvmResolutionTest.write(root, "Jvm.kt", implementation);
        var paths = actual ? List.of(common, platform) : List.of(common);
        var facts = new Facts(Facts.Category.CALLS, paths);
        new KotlinFacts().collect(facts, paths, List.of(), List.of(), List.of(), home, root.resolve("classes"), false,
            KotlinLanguageSettings.DEFAULT, List.of(common));
        JvmResolutionTest.require(facts.partial != actual, "actual availability controls compilation coverage");
        var calls = facts.observations();
        JvmResolutionTest.require(calls.size() == 1, "one authored expect call");
        if (actual) {
            JvmResolutionTest.require(calls.getFirst().target() != null, "runtime target established");
            JvmResolutionTest.require(calls.getFirst().target().source() == 1, "runtime target is selected actual source");
            JvmResolutionTest.require(calls.getFirst().target().range().start() == implementation.indexOf("fun load"), "actual callable scope: " + calls.getFirst().target().range());
        } else {
            JvmResolutionTest.require(calls.getFirst().target() == null, "missing runtime selection remains unresolved");
        }
    }

    private static void accessors(Path root, Path home) throws Exception {
        String text = "package sample\nclass Box { var value: Int = 0\n"
            + "get() = field\nset(v) { field = v } }\n"
            + "fun run(box: Box) { val x = box.value; box.value = x }\n";
        Path source = JvmResolutionTest.write(root, "Access.kt", text);
        var facts = new Facts(Facts.Category.CALLS, List.of(source));
        new KotlinFacts().collect(facts, List.of(source), List.of(), List.of(), List.of(), home, root.resolve("classes"), false,
            KotlinLanguageSettings.DEFAULT, List.of());
        JvmResolutionTest.require(!facts.partial, "accessors compile");
        var starts = facts.observations().stream().filter(fact -> fact.target() != null)
            .map(fact -> fact.target().range().start()).sorted().toList();
        JvmResolutionTest.require(starts.equals(List.of(text.indexOf("get()"), text.indexOf("set(v)"))), "getter and setter keep separate scopes");
    }

    private static void modules(Path root, Path home) throws Exception {
        var modules = new java.util.ArrayList<Path>();
        for (String name : List.of("first", "second")) {
            Path descriptor = JvmResolutionTest.write(root.resolve(name), "module-info.java", "module " + name + " { exports com.acme; }");
            String result = name.equals("first") ? "int" : "String";
            Path value = JvmResolutionTest.write(root.resolve(name), "Value.java", "package com.acme; public class Value { public static "
                + result + " marker() { return " + (result.equals("int") ? "1" : "\"other\"") + "; } }");
            Path classes = Files.createDirectories(root.resolve(name + "-classes"));
            int status = javax.tools.ToolProvider.getSystemJavaCompiler().run(null, null, null,
                "-proc:none", "-d", classes.toString(), descriptor.toString(), value.toString());
            JvmResolutionTest.require(status == 0, "compile selected module");
            modules.add(classes);
        }
        Path source = JvmResolutionTest.write(root, "Client.kt", "fun run(): Int = com.acme.Value.marker()\n");
        for (String selected : List.of("first", "second")) {
            var facts = new Facts(Facts.Category.CALLS, List.of(source));
            new KotlinFacts().collect(facts, List.of(source), List.of(), modules, List.of(selected), home,
                root.resolve(selected + "-output"), false, KotlinLanguageSettings.DEFAULT, List.of());
            JvmResolutionTest.require(facts.partial != selected.equals("first"), "Kotlin root module selects the visible candidate");
        }
    }

    private static void facades(Path root, Path home) throws Exception {
        String firstText = "@file:JvmName(\"Entry\")\n@file:JvmMultifileClass\npackage sample\n@JvmOverloads fun load(seed: Int = 3): Int = seed\n";
        String secondText = "@file:JvmName(\"Entry\")\n@file:JvmMultifileClass\npackage sample\n@JvmName(\"renamed\") fun other(): Int = 4\n";
        Path first = JvmResolutionTest.write(root, "First.kt", firstText), second = JvmResolutionTest.write(root, "Second.kt", secondText);
        var kotlinPaths = List.of(first, second);
        Path classes = root.resolve("classes");
        var library = new Facts(Facts.Category.CALLS, kotlinPaths);
        library.captureBinary = true;
        new KotlinFacts().collect(library, kotlinPaths, List.of(), List.of(), List.of(), home, classes, false, KotlinLanguageSettings.DEFAULT, List.of());
        JvmResolutionTest.require(!library.partial, "multifile facade compiles");
        JvmResolutionTest.require(library.binaryTargets().containsKey("sample/Entry/load()I"), "compiler emits default overload: " + library.binaryTargets() + " aliases " + library.binaryAliases);
        JvmResolutionTest.require(library.binaryTargets().get("sample/Entry/load()I").jvmCalls().size() >= 2, "generated overload retains emitted call chain");
        JvmResolutionTest.require(library.binaryTargets().containsKey("sample/Entry/renamed()I"), "compiler emits renamed facade");
        var cache = new KotlinBinaryCache();
        var scope = JvmContext.read(null).scope("fixture");
        var units = kotlinPaths.stream().map(JvmResolutionTest::unit).toList();
        var key = new KotlinBinaryCache.Key(scope, units, List.of());
        var inputs = new java.util.ArrayList<CollectorProtocol.Source>();
        var locations = new java.util.HashMap<String, Path>();
        for (Path path : kotlinPaths) {
            String unit = JvmResolutionTest.unit(path);
            var identity = CollectorProtocol.JSON.toJsonTree(java.util.Map.of("Released", java.util.Map.of("release", "fixture", "version", "1", "path", path.getFileName().toString()))).getAsJsonObject();
            inputs.add(new CollectorProtocol.Source(unit, path.getFileName().toString(), identity, Files.readString(path), path.getFileName().toString()));
            locations.put(unit, path);
        }
        int[] compilations = {0};
        var original = new Facts(Facts.Category.CALLS, kotlinPaths);
        var retained = cache.index(key, original, locations, inputs, () -> { compilations[0]++; return library; });
        var reversed = new Facts(Facts.Category.CALLS, List.of(second, first));
        var rebound = cache.index(key, reversed, locations, inputs, () -> { compilations[0]++; return library; });
        JvmResolutionTest.require(compilations[0] == 1, "linked Kotlin artifact compiles once per worker inventory");
        JvmResolutionTest.require(retained.get("sample/Entry/load()I").source() == 0 && rebound.get("sample/Entry/load()I").source() == 1, "retained target rebinds source indices for the selected Java compilation");
        JvmResolutionTest.require(reversed.declaration(rebound.get("sample/Entry/load()I")) != null, "retained target preserves declaration metadata");

        Path client = JvmResolutionTest.write(root, "Client.java", "class Client { int run() { return sample.Entry.load() + sample.Entry.load(2) + sample.Entry.renamed(); } }");
        var paths = List.of(client, first, second);
        var classpath = List.of(classes.toRealPath(), home.resolve("lib/kotlin-stdlib.jar"));
        var modulePaths = new java.util.ArrayList<Path>();
        var attachments = new java.util.ArrayList<List<Path>>();
        for (String moduleName : List.of("first", "second")) {
            Path moduleRoot = Files.createDirectories(root.resolve(moduleName));
            Path output = Files.createDirectories(moduleRoot.resolve("classes"));
            try (var files = Files.walk(classes)) {
                for (Path file : files.toList()) {
                    Path destination = output.resolve(classes.relativize(file));
                    if (Files.isDirectory(file)) Files.createDirectories(destination);
                    else Files.copy(file, destination);
                }
            }
            Path descriptor = JvmResolutionTest.write(moduleRoot, "module-info.java", "module " + moduleName + " { exports sample; }");
            int status = javax.tools.ToolProvider.getSystemJavaCompiler().run(null, null, null,
                "-proc:none", "--patch-module", moduleName + "=" + output, "-d", output.toString(), descriptor.toString());
            JvmResolutionTest.require(status == 0, "compile facade module descriptor");
            modulePaths.add(output.toRealPath());
            attachments.add(List.of(JvmResolutionTest.write(moduleRoot, "First.kt", firstText), JvmResolutionTest.write(moduleRoot, "Second.kt", secondText)));
        }
        var admitted = new java.util.ArrayList<Path>();
        admitted.add(client); attachments.forEach(admitted::addAll);
        for (int selected = 0; selected < 2; selected++) {
            var moduleFacts = new Facts(Facts.Category.CALLS, admitted);
            for (int index = 0; index < 2; index++) moduleFacts.linkedSources.put(modulePaths.get(index), attachments.get(index));
            moduleFacts.kotlinIndexer = selectedSources -> {
                var compiled = new Facts(Facts.Category.CALLS, admitted);
                compiled.captureBinary = true;
                new KotlinFacts().collect(compiled, selectedSources, classpath, List.of(), List.of(), home,
                    root.resolve("module-linked"), false, KotlinLanguageSettings.DEFAULT, List.of());
                JvmResolutionTest.require(!compiled.partial, "selected module sources compile");
                return compiled.binaryTargets();
            };
            JavacFacts.collect(moduleFacts, List.of(client), List.of(home.resolve("lib/kotlin-stdlib.jar")), modulePaths,
                List.of(selected == 0 ? "first" : "second"), null, Files.createDirectories(root.resolve("module-java-" + selected)), null);
            JvmResolutionTest.require(!moduleFacts.partial, "root module selects one same-address Kotlin facade");
            var selectedCalls = moduleFacts.observations();
            JvmResolutionTest.require(selectedCalls.size() == 3, "all selected facade calls retained");
            JvmResolutionTest.require(selectedCalls.getFirst().target().source() == 1 + selected * 2, "module selects its attached Kotlin implementation");
            JvmResolutionTest.require(selectedCalls.getFirst().target().jvmCalls().size() >= 2, "module retains generated overload chain");
        }
        Path context = root.resolve("context.json");
        var artifact = new JvmContext.Artifact(classes.toRealPath().toString(), kotlinPaths.stream().map(JvmResolutionTest::unit).toList(), null);
        Files.writeString(context, CollectorProtocol.JSON.toJson(java.util.Map.of("compilations", List.of(java.util.Map.of(
            "task", "compileJava", "selected", List.of(JvmResolutionTest.unit(client)), "support", List.of(),
            "classpath", classpath.stream().map(Path::toString).toList(), "artifacts", List.of(artifact))))));
        var response = JvmResolutionTest.worker(paths, List.of("--jvm-context", context.toString(), "--kotlin-home", home.toString()), false, 3);
        var declarations = response.getAsJsonObject("bindings").getAsJsonArray("declarations");
        JvmResolutionTest.require(declarations.size() == 2, "worker emits Kotlin facade target bindings");
        JvmResolutionTest.require(response.getAsJsonObject("bindings").getAsJsonArray("owners").asList().stream().filter(row -> row.getAsJsonObject().get("source").getAsString().contains("&path=")).count() == 1, "worker emits Java caller owner");
        var claims = response.getAsJsonObject("bindings").getAsJsonArray("claims");
        var authored = claims.asList().stream().map(row -> row.getAsJsonObject().getAsJsonObject("occurrence"))
            .filter(row -> row.get("source").getAsString().contains("&path=")).toList();
        JvmResolutionTest.require(authored.size() == 3, "worker emits each authored facade call");
        JvmResolutionTest.require(authored.getFirst().getAsJsonObject("target").getAsJsonObject("candidate").get("member").getAsString().equals("sample/Entry/load()I"), "worker publishes generated overload target");
        JvmResolutionTest.require(claims.asList().stream().map(row -> row.getAsJsonObject().getAsJsonObject("occurrence"))
            .anyMatch(row -> row.getAsJsonArray("kinds").size() == 2 && row.getAsJsonObject("target").get("source").getAsString().contains("&path=")), "generated alias chain reaches selected Kotlin implementation");

    }

    public static void main(String[] args) throws Exception {
        Path root = Files.createTempDirectory("kotlin-resolution-test-");
        try {
            Path home = Path.of(args[0]);
            runtime(root.resolve("actual"), home, true);
            runtime(root.resolve("missing"), home, false);
            accessors(root.resolve("accessors"), home);
            modules(root.resolve("modules"), home);
            facades(root.resolve("facades"), home);
            System.out.println("5 Kotlin resolution cases passed");
        } finally {
            try (var paths = Files.walk(root)) {
                for (Path path : paths.sorted(Comparator.reverseOrder()).toList()) Files.delete(path);
            }
        }
    }
}
