import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import javax.tools.ToolProvider;

public final class JvmResolutionTest {
    static Path write(Path root, String path, String text) throws Exception {
        Path target = root.resolve(path);
        Files.createDirectories(target.getParent());
        Files.writeString(target, text);
        return target;
    }

    static void require(boolean condition, String detail) {
        if (!condition) throw new AssertionError(detail);
    }

    private static void modules(Path root, String selected) throws Exception {
        String parser = "package com.acme; public class Parser { "
            + "public static int load(int value) { return value; } "
            + "public static int load(String value) { return value.length(); } }";
        Path modules = root.resolve("modules");
        var paths = new ArrayList<Path>();
        paths.add(write(modules, "reader/Client.java",
            "package client; class Client { int run() { return com.acme.Parser.load(\"x\"); } }"));
        paths.add(write(modules, "first/Parser.java", parser));
        paths.add(write(modules, "second/Parser.java", parser));
        paths.add(write(modules, "reader/module-info.java", "module reader { requires " + selected + "; }"));
        paths.add(write(modules, "first/module-info.java", "module first { exports com.acme; }"));
        paths.add(write(modules, "second/module-info.java", "module second { exports com.acme; }"));
        var response = worker(paths, List.of("--root-module", "reader"), true, 1);
        String selectedUnit = response.getAsJsonArray("observations").get(0).getAsJsonObject()
            .getAsJsonObject("target").get("unit").getAsString();
        require(selectedUnit.equals("rift://source?namespace=local&path=" + selected + "/Parser.java"), "worker target retains selected module source");
        require(response.getAsJsonArray("observations").get(0).getAsJsonObject().getAsJsonObject("target").getAsJsonObject("range").get("start").getAsInt() == parser.indexOf("public static int load(String"), "worker selects String overload");
        var bindings = response.getAsJsonObject("bindings");
        require(bindings.getAsJsonArray("owners").size() == 1, "worker emits exact callable owner");
        var candidate = bindings.getAsJsonArray("declarations").get(0).getAsJsonObject().getAsJsonObject("target").getAsJsonObject("candidate");
        require(candidate.getAsJsonObject("binding").get("jpms.module").getAsString().equals(selected), "candidate carries compiler-selected JPMS module");
    }

    static String unit(Path path) {
        return "rift://source?namespace=local&path=" + sourceKey(path);
    }

    private static String sourceKey(Path path) {
        Path parent = path.getParent();
        if (parent.getFileName().toString().equals("src")) parent = parent.getParent();
        return parent.getFileName() + "/" + path.getFileName();
    }

    private static void frame(java.io.OutputStream output, Object message) throws Exception {
        byte[] body = CollectorProtocol.JSON.toJson(message).getBytes(StandardCharsets.UTF_8);
        output.write(("Content-Length: " + body.length + "\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
        output.write(body);
    }

    static com.google.gson.JsonObject worker(List<Path> paths, List<String> arguments, boolean modules, int count) throws Exception {
        var command = new ArrayList<>(List.of(Path.of(System.getProperty("java.home"), "bin", "java").toString()));
        if (arguments.contains("--kotlin-home")) command.addAll(List.of("--limit-modules=java.se,jdk.compiler,jdk.zipfs,jdk.management", "--sun-misc-unsafe-memory-access=deny", "-Xmx768m"));
        command.addAll(List.of("-cp", System.getProperty("java.class.path"), "JvmCollector"));
        command.addAll(arguments);
        Path capture = Files.createTempDirectory(paths.getFirst().getParent(), "capture-");
        var captureSources = paths.stream().map(path -> Map.of("unit", unit(path), "path", path.toString(),
            "filename", path.getFileName().toString())).toList();
        Path captureManifest = capture.resolve("sources.json");
        Files.writeString(captureManifest, CollectorProtocol.JSON.toJson(Map.of("producer", "jvm.compiler", "revision", "a".repeat(64),
            "context", "b".repeat(64), "category", "calls", "sources", captureSources)));
        var captured = new ProcessBuilder(java.util.Objects.requireNonNull(System.getenv("RIFT_COLLECT")), "static",
            captureManifest.toString(), capture.resolve("syntax.sqlite").toString()).redirectError(ProcessBuilder.Redirect.INHERIT).start();
        String captureOutput = new String(captured.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        require(captured.waitFor(30, TimeUnit.SECONDS) && captured.exitValue() == 0, "host captures source identities");
        var identities = new java.util.HashMap<String, List<Integer>>();
        for (String line : captureOutput.lines().toList()) {
            var row = CollectorProtocol.JSON.fromJson(line, com.google.gson.JsonObject.class);
            identities.put(row.get("unit").getAsString(), row.getAsJsonArray("source_identity").asList().stream()
                .map(com.google.gson.JsonElement::getAsInt).toList());
        }
        var sources = new ArrayList<CollectorProtocol.Source>();
        for (int index = 0; index < paths.size(); index++) {
            Path path = paths.get(index);
            String unit = unit(path);
            sources.add(new CollectorProtocol.Source(unit, path.getFileName().toString(), identities.get(unit), Files.readString(path), sourceKey(path)));
            if (modules) {
                if (index > 0) command.addAll(List.of("--source-unit", unit));
                command.addAll(List.of("--module-source", unit + "=" + path.getParent().getFileName()));
            }
        }
        var process = new ProcessBuilder(command).redirectError(ProcessBuilder.Redirect.INHERIT).start();
        try {
            try (var output = process.getOutputStream()) {
                frame(output, Map.of("jsonrpc", "2.0", "id", 1, "method", "extractor/extract",
                    "params", new CollectorProtocol.Extraction(Facts.Category.CALLS, sources.getFirst())));
                for (int index = 1; index < sources.size(); index++) {
                    frame(output, Map.of("jsonrpc", "2.0", "id", "source-" + index, "result", sources.get(index)));
                }
            }
            var received = java.util.concurrent.CompletableFuture.supplyAsync(() -> {
                try { return process.getInputStream().readAllBytes(); }
                catch (java.io.IOException error) { throw new java.io.UncheckedIOException(error); }
            });
            require(process.waitFor(30, TimeUnit.SECONDS), "worker completes before deadline");
            require(process.exitValue() == 0, "worker accepts module source selection");
            String output = new String(received.get(), StandardCharsets.UTF_8);
            var response = CollectorProtocol.JSON.fromJson(output.substring(output.lastIndexOf("{\"jsonrpc\":")),
                com.google.gson.JsonObject.class).getAsJsonObject("result");
            require(response.get("coverage").getAsString().equals("complete"), "worker compiles selected graph");
            var observations = response.getAsJsonArray("observations");
            long generatedCalls = response.getAsJsonObject("bindings").getAsJsonArray("claims").asList().stream()
                .map(row -> row.getAsJsonObject().getAsJsonObject("occurrence"))
                .filter(row -> row.get("source").getAsString().contains("&path=")).count();
            require(observations.size() + generatedCalls == count, "worker retains authored calls");
            Path publication = Files.createTempDirectory(paths.getFirst().getParent(), "publication-");
            var admitted = new ArrayList<Object>();
            for (int index = 0; index < paths.size(); index++) {
                Path path = paths.get(index);
                admitted.add(Map.of("unit", unit(path), "path", path.toString(), "filename", path.getFileName().toString(), "selected", index == 0));
            }
            Path manifest = publication.resolve("sources.json");
            Files.writeString(manifest, CollectorProtocol.JSON.toJson(Map.of("producer", "jvm.compiler", "revision", "a".repeat(64), "context", "b".repeat(64), "category", "calls", "sources", admitted)));
            String body = CollectorProtocol.JSON.toJson(Map.of("jsonrpc", "2.0", "id", 1, "result", response));
            String host = "import sys; b=sys.argv[1].encode(); sys.stdout.buffer.write(('Content-Length: %d\\r\\n\\r\\n'%len(b)).encode()+b); sys.stdout.flush(); sys.stdin.buffer.read()";
            var replay = new ProcessBuilder(java.util.Objects.requireNonNull(System.getenv("RIFT_COLLECT"), "RIFT_COLLECT names the candidate publication binary"),
                "collect", manifest.toString(), publication.resolve("cache.sqlite").toString(), "--", "python3", "-c", host, body)
                .redirectError(ProcessBuilder.Redirect.INHERIT).start();
            String published = new String(replay.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
            require(replay.waitFor(30, TimeUnit.SECONDS) && replay.exitValue() == 0, "Rust accepts compiler-emitted bindings and alias claims: " + published);
            var rows = CollectorProtocol.JSON.fromJson(published, com.google.gson.JsonObject.class).getAsJsonObject("batch").getAsJsonArray("occurrences");
            require(rows.size() >= count, "candidate publication retains every compiler-selected call");
            return response;
        } finally {
            process.destroyForcibly();
        }
    }

    private static Path library(Path root, String classifier, String result) throws Exception {
        Path source = write(root, classifier + "/src/Value.java",
            "package com.acme; public class Value { public static " + result + " marker() { return "
                + (result.equals("int") ? "1" : "\"other\"") + "; } }");
        Path classes = Files.createDirectories(root.resolve(classifier + "/classes"));
        int status = ToolProvider.getSystemJavaCompiler().run(null, null, null,
            "-proc:none", "-d", classes.toString(), source.toString());
        require(status == 0, "compile selected artifact");
        Path jar = root.resolve("library-1.0-" + classifier + ".jar");
        int archived = java.util.spi.ToolProvider.findFirst("jar").orElseThrow().run(System.out, System.err,
            "--create", "--file", jar.toString(), "-C", classes.toString(), ".");
        require(archived == 0, "package selected classifier");
        return jar;
    }

    private static void classpath(Path root) throws Exception {
        Path first = library(root, "linux", "int");
        Path second = library(root, "windows", "String");
        Path client = write(root, "Client.java",
            "class Client { int run() { return com.acme.Value.marker(); } }");
        Path output = Files.createDirectories(root.resolve("output"));
        for (boolean selected : List.of(true, false)) {
            var facts = new Facts(Facts.Category.CALLS, List.of(client));
            JavacFacts.collect(facts, List.of(client), selected ? List.of(first, second) : List.of(second, first),
                List.of(), List.of(), null, output, null);
            require(facts.partial != selected, "classpath order selects the classified archive");
        }
    }

    private static void artifactSources(Path root) throws Exception {
        Path first = library(root, "linux", "int");
        Path second = library(root, "windows", "String");
        Path client = write(root, "Client.java", "class Client { Object run() { return com.acme.Value.marker(); } }");
        Path linux = root.resolve("linux/src/Value.java");
        Path windows = root.resolve("windows/src/Value.java");
        var paths = List.of(client, linux, windows);
        Path output = Files.createDirectories(root.resolve("out"));
        for (boolean selected : List.of(true, false)) {
            var artifacts = new ArrayList<JvmContext.Artifact>();
            for (int index = 1; index < paths.size(); index++) {
                Path source = paths.get(index);
                String unit = unit(source);
                artifacts.add(new JvmContext.Artifact((index == 1 ? first : second).toString(), List.of(unit),
                    new JvmContext.Coordinate("com.acme", "library", "1.0", "jar", index == 1 ? "linux" : "windows")));
            }
            Path context = root.resolve("context.json");
            Files.writeString(context, CollectorProtocol.JSON.toJson(Map.of("compilations", List.of(Map.of(
                "task", "compile", "selected", List.of(unit(client)),
                "support", List.of(), "classpath", selected ? List.of(first.toString(), second.toString()) : List.of(second.toString(), first.toString()),
                "artifacts", artifacts)))));
            var response = worker(paths, List.of("--jvm-context", context.toString()), false, 1);
            String target = response.getAsJsonArray("observations").get(0).getAsJsonObject()
                .getAsJsonObject("target").get("unit").getAsString();
            require(target.equals(unit(paths.get(selected ? 1 : 2))), "worker links the binary-selected classifier");
            String coordinate = response.getAsJsonObject("bindings").getAsJsonArray("declarations").get(0).getAsJsonObject().getAsJsonObject("target").getAsJsonObject("candidate").getAsJsonObject("binding").get("maven.artifact").getAsString();
            require(coordinate.equals("com.acme:library:jar:" + (selected ? "linux" : "windows") + ":1.0"), "candidate retains binary-selected artifact and classifier");
            var exported = JvmContext.read(context).scope(unit(client)).artifacts();
            require(exported.get(selected ? 0 : 1).coordinate().classifier().equals(selected ? "linux" : "windows"),
                "complete Maven classifier selection survives context export");
        }
        Path classes = root.resolve("linux/classes");
        var directory = new Facts(Facts.Category.CALLS, paths);
        directory.linkedSources.put(classes.toRealPath(), List.of(linux));
        JavacFacts.collect(directory, List.of(client), List.of(classes, second), List.of(), List.of(), null,
            output, null);
        require(!directory.partial && directory.observations().getFirst().target().source() == 1,
            "class directory retains its own source attachment");
        var facts = new Facts(Facts.Category.CALLS, paths);
        facts.linkedSources.put(second.toRealPath(), List.of(windows));
        JavacFacts.collect(facts, List.of(client), List.of(first, second), List.of(), List.of(), null,
            output, null);
        require(!facts.partial && facts.observations().getFirst().target() == null, "unlinked selected binary remains unresolved");
        var mismatch = new Facts(Facts.Category.CALLS, paths);
        mismatch.linkedSources.put(first.toRealPath(), List.of(windows));
        JavacFacts.collect(mismatch, List.of(client), List.of(first, second), List.of(), List.of(), null,
            output, null);
        require(!mismatch.partial && mismatch.observations().getFirst().target() == null,
            "source from another classifier cannot match by member name");
    }

    public static void main(String[] args) throws Exception {
        Path root = Files.createTempDirectory("jvm-resolution-test-");
        try {
            var retained = new Facts(Facts.Category.CALLS, List.of());
            for (int index = 0; index < 20_000; index++) retained.add(new Facts.Range(index, index + 1), null, null);
            require(retained.observations().size() == 20_000, "all distinct compiler observations retained");
            retained.binaryDeclarations.put("target", new Facts.Anchor(0, new Facts.Range(0, 1)));
            for (int index = 100; index >= 0; index--) retained.binaryAlias("alias" + index, index == 100 ? "target" : "alias" + (index + 1));
            require(retained.binaryTargets().get("alias0").jvmCalls().size() == 102, "entire acyclic alias chain retained");
            modules(root.resolve("first"), "first");
            modules(root.resolve("second"), "second");
            classpath(root.resolve("classpath"));
            artifactSources(root.resolve("artifacts"));
            System.out.println("4 JVM resolution cases passed");
        } finally {
            try (var paths = Files.walk(root)) {
                for (Path path : paths.sorted(Comparator.reverseOrder()).toList()) Files.delete(path);
            }
        }
    }
}
