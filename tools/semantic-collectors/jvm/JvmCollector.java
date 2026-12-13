import com.google.gson.annotations.SerializedName;
import java.io.IOException;
import java.lang.management.ManagementFactory;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileVisitResult;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.SimpleFileVisitor;
import java.nio.file.StandardOpenOption;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.TreeSet;
import javax.lang.model.SourceVersion;

public final class JvmCollector {
    private static final int SOURCE_BYTES_MAX = 1 << 20;
    private static final int SUPPORT_BYTES_MAX = 4 << 20;
    private static final int SUPPORT_COUNT_MAX = 512;
    private static final int OBSERVATIONS_MAX = 16_384;

    enum Coverage {
        @SerializedName("complete") COMPLETE,
        @SerializedName("partial") PARTIAL,
        @SerializedName("unsupported") UNSUPPORTED
    }

    enum Evidence {
        @SerializedName("resolution") RESOLUTION,
        @SerializedName("unresolved") UNRESOLVED
    }

    record Anchor(String unit, String sourceSha256, Facts.Range range) {}
    record Observation(String id, Facts.Range occurrence, Facts.Range enclosing, Anchor target,
        Evidence evidence) {}
    record Batch(Coverage coverage, List<Observation> observations, com.google.gson.JsonObject bindings) {}

    enum Language {
        JAVA(".java"), KOTLIN(".kt");

        private final String suffix;
        Language(String suffix) {
            this.suffix = suffix;
        }

        boolean matches(String filename) {
            return filename.endsWith(suffix) && filename.length() > suffix.length();
        }
    }

    private final CollectorProtocol protocol;
    private final Options options;
    private final JvmContext context;
    private KotlinCompiler kotlin;
    private final KotlinBinaryCache linkedKotlin = new KotlinBinaryCache();

    private JvmCollector(CollectorProtocol protocol, Options options) throws IOException {
        this.protocol = protocol;
        this.options = options;
        context = JvmContext.read(options.jvmContext());
    }

    public static void main(String[] arguments) throws Exception {
        var protocol = new CollectorProtocol(System.in, System.out);
        System.setOut(System.err);
        var options = Options.parse(arguments);
        if (options.kotlinHome() != null) {
            requireRestrictedJvm();
        }
        var collector = new JvmCollector(protocol, options);
        for (var request = protocol.next(); request != null; request = protocol.next()) {
            protocol.reply(request.id(), collector.extract(request.params()));
        }
    }

    private static void requireRestrictedJvm() {
        String prefix = "--sun-misc-unsafe-memory-access=";
        var policy = ManagementFactory.getRuntimeMXBean().getInputArguments().stream()
            .filter(argument -> argument.startsWith(prefix))
            .reduce((first, last) -> last);
        if (policy.filter((prefix + "deny")::equals).isEmpty()
            || ModuleLayer.boot().findModule("jdk.unsupported").isPresent()) {
            throw new IllegalArgumentException("Kotlin collection requires restricted JVM options: "
                + "--sun-misc-unsafe-memory-access=deny "
                + "and --limit-modules=java.se,jdk.compiler,jdk.zipfs,jdk.management");
        }
    }

    private Batch extract(CollectorProtocol.Extraction request) throws Exception {
        Integer limit = request.observationsMax();
        if (request.category() == null || limit == null
            || limit < 0 || limit > OBSERVATIONS_MAX || request.source() == null) {
            throw new IOException("invalid extraction parameters");
        }
        var selected = request.source();
        String name = filename(selected);
        Language language;
        if (Language.JAVA.matches(name)) {
            language = Language.JAVA;
        } else if (Language.KOTLIN.matches(name) && options.kotlinHome() != null) {
            language = Language.KOTLIN;
        } else {
            return new Batch(Coverage.UNSUPPORTED, List.of(), null);
        }

        var scope = context.scope(selected.unit());
        var supports = new LinkedHashSet<>(scope.support());
        supports.addAll(options.support());
        var compilationSources = Set.copyOf(supports);
        for (var artifact : scope.artifacts()) supports.addAll(artifact.sources());
        supports.remove(selected.unit());
        var classpath = new LinkedHashSet<>(scope.classpath());
        classpath.addAll(options.classpath());
        var libraries = List.copyOf(classpath);
        try (var staging = new Staging(Files.createTempDirectory("rift-jvm-"), language)) {
            var input = AdmitSource.from(selected, language);
            staging.add(input, true);
            int supportBytes = 0;
            int supportCount = 0;
            boolean partial = false;
            for (String unit : supports) {
                if (++supportCount > SUPPORT_COUNT_MAX) {
                    partial = true;
                    break;
                }
                var source = protocol.supportingSource(unit);
                if (source == null) {
                    partial = true;
                    continue;
                }
                String filename = filename(source);
                if (!Language.JAVA.matches(filename)
                    && (options.kotlinHome() == null || !Language.KOTLIN.matches(filename))) {
                    continue;
                }

                var supporting = AdmitSource.from(source, language);
                supportBytes += supporting.offsets().bytes();
                if (supportBytes > SUPPORT_BYTES_MAX) {
                    partial = true;
                    break;
                }
                staging.add(supporting, compilationSources.contains(unit));
            }

            var facts = new Facts(request.category(), limit, staging.paths);
            for (var artifact : scope.artifacts()) {
                var linked = new ArrayList<Path>();
                for (String unit : artifact.sources()) {
                    Path path = staging.units.get(unit);
                    if (path != null) linked.add(path);
                }
                facts.linkedSources.put(Path.of(artifact.binary()).toRealPath(), List.copyOf(linked));
            }
            if (language == Language.JAVA) {
                if (options.kotlinHome() != null) {
                    if (kotlin == null) kotlin = ServiceLoader.load(KotlinCompiler.class).findFirst()
                        .orElseThrow(() -> new IOException("Kotlin compiler is unavailable"));
                    facts.kotlinIndexer = paths -> {
                        var units = paths.stream().map(path -> staging.sources.get(facts.source(path)).source().unit()).toList();
                        var key = new KotlinBinaryCache.Key(scope, units, libraries);
                        return linkedKotlin.index(key, facts, staging.units, staging.sources.stream().map(AdmitSource::source).toList(), () -> {
                            var compiled = new Facts(request.category(), limit, staging.paths);
                            compiled.captureBinary = true;
                            kotlin.collect(compiled, paths, libraries, options.modulepath(), options.rootModules(), options.kotlinHome(),
                                Files.createTempDirectory(staging.root, "linked-"), false, scope.kotlin(), List.of());
                            return compiled;
                        });
                    };
                }
                Path module = staging.root.resolve("module");
                JavacFacts.collect(facts, staging.compilationPaths, libraries, options.modulepath(), options.rootModules(),
                    options.sourceModules().isEmpty() ? null : staging.root.resolve("modules"), staging.root,
                    Files.isDirectory(module) ? options.javaModule() + "=" + module : null);
            } else {
                if (kotlin == null) {
                    kotlin = ServiceLoader.load(KotlinCompiler.class).findFirst()
                        .orElseThrow(() -> new IOException("Kotlin compiler is unavailable"));
                }
                kotlin.collect(facts, staging.compilationPaths, libraries, options.modulepath(), options.rootModules(), options.kotlinHome(),
                    staging.root.resolve("classes"), options.kotlinStdlib(), scope.kotlin(), staging.commonSources());
            }
            return staging.batch(facts, partial, scope, libraries);
        }
    }

    private static String filename(CollectorProtocol.Source source) throws IOException {
        if (source.filename() == null) {
            throw new IOException("missing source filename");
        }
        String name = source.filename().replace('\\', '/');
        return name.substring(name.lastIndexOf('/') + 1);
    }

    private record AdmitSource(CollectorProtocol.Source source, String filename, SourceOffsets offsets) {
        static AdmitSource from(CollectorProtocol.Source source, Language language) throws IOException {
            String name = JvmCollector.filename(source);
            if (name.indexOf(':') >= 0 || name.chars().anyMatch(character -> character < 32)) {
                throw new IOException("invalid compiler source filename");
            }
            if (source.text() == null || source.unit() == null || source.sha256() == null) {
                throw new IOException("missing source content or identity");
            }
            var offsets = new SourceOffsets(source.text(), Language.KOTLIN.matches(name));
            if (offsets.bytes() > SOURCE_BYTES_MAX) {
                throw new IOException("source exceeds its byte bound");
            }
            return new AdmitSource(source, name, offsets);
        }

        Anchor anchor(Facts.Anchor target) throws IOException {
            return new Anchor(source.unit(), source.sha256(), offsets.bytes(target.range()));
        }
    }

    private final class Staging implements AutoCloseable {
        private final Path root;
        private final Language language;
        private final List<AdmitSource> sources = new ArrayList<>();
        private final List<Path> paths = new ArrayList<>();
        private final List<Path> compilationPaths = new ArrayList<>();
        private final Map<String, Path> units = new HashMap<>();

        Staging(Path root, Language language) throws IOException {
            this.root = root.toRealPath();
            this.language = language;
        }

        void add(AdmitSource input, boolean compilationSource) throws IOException {
            boolean patched = language == Language.JAVA && options.moduleSources().contains(input.source().unit());
            String sourceModule = options.sourceModules().get(input.source().unit());
            Path folder = sourceModule == null
                ? root.resolve(patched ? "module" : "source")
                : root.resolve("modules").resolve(sourceModule);
            if (!input.filename().equals("module-info.java")) {
                folder = folder.resolve(Integer.toString(paths.size()));
            }
            Files.createDirectories(folder);
            Path path = folder.resolve(input.filename());
            String text = input.source().text();
            if (Language.KOTLIN.matches(input.filename())) {
                text = text.replace("\r\n", "\n").replace('\r', '\n');
            }
            Files.writeString(path, text, StandardCharsets.UTF_8, StandardOpenOption.CREATE_NEW);
            paths.add(path);
            if (compilationSource) compilationPaths.add(path);
            units.put(input.source().unit(), path);
            sources.add(input);
        }

        List<Path> commonSources() {
            var selected = new ArrayList<Path>();
            for (int index = 0; index < sources.size(); index++) {
                if (options.commonSources().contains(sources.get(index).source().unit())) {
                    selected.add(paths.get(index));
                }
            }
            return List.copyOf(selected);
        }

        Batch batch(Facts facts, boolean partial, JvmContext.Scope scope, List<Path> classpath) throws IOException {
            var selected = sources.get(0).offsets();
            var observations = new ArrayList<Observation>();
            for (var fact : facts.observations()) {
                if (facts.category == Facts.Category.CALLS && fact.target() != null && fact.target().jvmCalls() != null
                    && facts.declaration(fact.target()) != null && fact.enclosing() != null && facts.declaration(new Facts.Anchor(0, fact.enclosing())) != null) continue;
                Anchor target = fact.target() == null ? null
                    : sources.get(fact.target().source()).anchor(fact.target());
                observations.add(new Observation(Integer.toString(observations.size()),
                    selected.bytes(fact.occurrence()), selected.bytes(fact.enclosing()), target,
                    target == null ? Evidence.UNRESOLVED : Evidence.RESOLUTION));
            }
            return new Batch(partial || facts.partial ? Coverage.PARTIAL : Coverage.COMPLETE, observations, JvmBindings.emit(facts, sources.stream().map(AdmitSource::source).toList(), sources.stream().map(AdmitSource::offsets).toList(), scope, classpath, options.modulepath(), options.rootModules(), options.sourceModules()));
        }

        @Override
        public void close() throws IOException {
            Files.walkFileTree(root, new SimpleFileVisitor<>() {
                @Override
                public FileVisitResult visitFile(Path file, BasicFileAttributes attributes) throws IOException {
                    Files.delete(file);
                    return FileVisitResult.CONTINUE;
                }

                @Override
                public FileVisitResult postVisitDirectory(Path directory, IOException error) throws IOException {
                    if (error != null) {
                        throw error;
                    }
                    Files.delete(directory);
                    return FileVisitResult.CONTINUE;
                }
            });
        }
    }

    private record Options(List<Path> classpath, List<Path> modulepath, List<String> rootModules,
        List<String> support, Set<String> moduleSources, Map<String, String> sourceModules, Set<String> commonSources,
        Path kotlinHome, boolean kotlinStdlib, String javaModule, Path jvmContext) {
        static Options parse(String[] args) throws IOException {
            var classpath = new ArrayList<Path>();
            var modulepath = new ArrayList<Path>();
            var rootModules = new LinkedHashSet<String>();
            var support = new LinkedHashSet<String>();
            var moduleSources = new TreeSet<String>();
            var sourceModules = new HashMap<String, String>();
            var commonSources = new TreeSet<String>();
            Path kotlinHome = null;
            Path jvmContext = null;
            boolean kotlinStdlib = false;
            String javaModule = null;
            for (int index = 0; index < args.length; index++) {
                String option = args[index];
                if (option.equals("--kotlin-stdlib")) {
                    kotlinStdlib = true;
                    continue;
                }
                if (++index == args.length) {
                    throw new IllegalArgumentException("missing value for " + option);
                }
                String value = args[index];
                switch (option) {
                    case "--common-source" -> commonSources.add(value);
                    case "--module-source" -> {
                        int separator = value.lastIndexOf('=');
                        if (separator <= 0 || !SourceVersion.isName(value.substring(separator + 1))) {
                            throw new IllegalArgumentException("invalid module source selection");
                        }
                        String unit = value.substring(0, separator);
                        if (sourceModules.putIfAbsent(unit, value.substring(separator + 1)) != null) {
                            throw new IllegalArgumentException("repeated module source selection");
                        }
                    }
                    case "--module-path" -> modulepath.add(Path.of(value).toRealPath());
                    case "--root-module" -> {
                        if (!SourceVersion.isName(value)) {
                            throw new IllegalArgumentException("invalid root module name");
                        }
                        rootModules.add(value);
                    }
                    case "--classpath" -> classpath.add(Path.of(value).toRealPath());
                    case "--source-unit" -> support.add(value);
                    case "--java-module-source" -> moduleSources.add(value);
                    case "--kotlin-home" -> kotlinHome = Path.of(value).toRealPath();
                    case "--jvm-context" -> jvmContext = Path.of(value).toRealPath();
                    case "--java-module" -> javaModule = value;
                    default -> throw new IllegalArgumentException("unknown collector option " + option);
                }
            }
            if (kotlinStdlib && kotlinHome == null) {
                throw new IllegalArgumentException("--kotlin-stdlib requires --kotlin-home");
            }
            if ((javaModule == null) != moduleSources.isEmpty()) {
                throw new IllegalArgumentException("--java-module and --java-module-source require each other");
            }
            if (javaModule != null && !SourceVersion.isName(javaModule)) {
                throw new IllegalArgumentException("invalid Java module name");
            }
            if (!moduleSources.isEmpty() && !sourceModules.isEmpty()) {
                throw new IllegalArgumentException("patch modules and module source selection are exclusive");
            }
            support.addAll(moduleSources);
            support.addAll(sourceModules.keySet());
            support.addAll(commonSources);
            if (support.size() > SUPPORT_COUNT_MAX) {
                throw new IllegalArgumentException("supporting source count exceeds its bound");
            }
            return new Options(List.copyOf(classpath), List.copyOf(modulepath), List.copyOf(rootModules),
                List.copyOf(support), Set.copyOf(moduleSources), Map.copyOf(sourceModules), Set.copyOf(commonSources),
                kotlinHome, kotlinStdlib, javaModule, jvmContext);
        }
    }
}
