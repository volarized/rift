import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.regex.Pattern;

final class JvmContext {
    private static final Pattern VERSION = Pattern.compile("[0-9]+(?:\\.[0-9]+)?");
    private static final String IDENTIFIER = "[\\p{L}_][\\p{L}\\p{Nd}_]*";
    private static final Pattern OPT_IN = Pattern.compile(IDENTIFIER + "(?:\\." + IDENTIFIER + ")*");
    private static final Scope DEFAULT = new Scope(List.of(), List.of(), List.of(), KotlinLanguageSettings.DEFAULT);

    record Scope(List<String> support, List<Path> classpath, List<Artifact> artifacts, KotlinLanguageSettings kotlin) {}
    record Coordinate(String group, String name, String version, String extension, String classifier) {
        Coordinate {
            for (String value : List.of(group, name, version, extension, classifier)) {
                if (value.chars().anyMatch(Character::isISOControl)) {
                    throw new IllegalArgumentException("invalid artifact coordinate");
                }
            }
            if (group.isEmpty() || name.isEmpty() || version.isEmpty() || extension.isEmpty()) {
                throw new IllegalArgumentException("incomplete artifact coordinate");
            }
        }
    }
    record Artifact(String binary, List<String> sources, Coordinate coordinate) {}
    private record Report(List<Compilation> compilations) {}
    private record Compilation(String task, List<String> selected, List<String> support,
        List<String> classpath, List<Artifact> artifacts, KotlinOptions kotlin) {}
    private record KotlinOptions(List<String> optIns, String languageVersion, String apiVersion,
        String jvmTarget, List<String> friendPaths) {
        KotlinLanguageSettings settings() {
            if (optIns.stream().anyMatch(optIn -> !OPT_IN.matcher(optIn).matches())
                || !version(languageVersion) || !version(apiVersion) || !version(jvmTarget)) {
                throw new IllegalArgumentException("invalid Gradle Kotlin compiler settings");
            }
            return new KotlinLanguageSettings(optIns, languageVersion, apiVersion, jvmTarget, paths(friendPaths));
        }

        private static boolean version(String value) {
            return value == null || VERSION.matcher(value).matches();
        }
    }

    private final Map<String, Scope> scopes;
    private final boolean supplied;

    private JvmContext(Map<String, Scope> scopes, boolean supplied) {
        this.scopes = Map.copyOf(scopes);
        this.supplied = supplied;
    }

    static JvmContext read(Path path) throws IOException {
        if (path == null) {
            return new JvmContext(Map.of(), false);
        }
        Report report;
        try (var input = Files.newInputStream(path)) {
            byte[] bytes = input.readAllBytes();

            String text = StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
            report = CollectorProtocol.JSON.fromJson(text, Report.class);
        }
        var scopes = new HashMap<String, Scope>();
        for (Compilation compilation : report.compilations()) {
            if (compilation.artifacts() == null) {
                throw new IOException("invalid JVM artifact selection");
            }
            var binaries = new java.util.HashSet<Path>();
            var classpath = paths(compilation.classpath());
            var classpathEntries = new java.util.HashSet<Path>();
            for (Path entry : classpath) classpathEntries.add(entry.toRealPath());
            for (var artifact : compilation.artifacts()) {
                Path binary = Path.of(artifact.binary()).toRealPath();
                if (!binaries.add(binary) ||
                    !classpathEntries.contains(binary)) {
                    throw new IOException("artifact does not belong to one selected classpath entry");
                }
            }
            var kotlin = compilation.kotlin() == null ? KotlinLanguageSettings.DEFAULT : compilation.kotlin().settings();
            var scope = new Scope(List.copyOf(compilation.support()), classpath, List.copyOf(compilation.artifacts()), kotlin);
            for (String unit : compilation.selected()) {
                if (scopes.putIfAbsent(unit, scope) != null) {
                    throw new IOException("ambiguous JVM compilation for " + unit + " in " + compilation.task());
                }
            }
        }
        return new JvmContext(scopes, true);
    }

    private static List<Path> paths(List<String> paths) {
        return paths.stream().map(Path::of).map(path -> path.toAbsolutePath().normalize()).toList();
    }

    Scope scope(String unit) throws IOException {
        if (!supplied) {
            return DEFAULT;
        }
        Scope scope = scopes.get(unit);
        if (scope == null) {
            throw new IOException("no JVM compilation for " + unit);
        }
        return scope;
    }
}
