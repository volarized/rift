import com.sun.source.tree.CompilationUnitTree;
import com.sun.source.tree.Tree;
import com.sun.source.util.JavacTask;
import com.sun.source.util.TreePathScanner;
import com.sun.source.util.Trees;
import java.io.IOException;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import javax.lang.model.element.Element;
import javax.lang.model.element.ExecutableElement;
import javax.lang.model.element.TypeElement;
import javax.lang.model.util.Elements;
import javax.lang.model.util.Types;
import javax.tools.Diagnostic;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;

final class BinarySources {
    private final Facts facts;
    private final List<Path> classpath;
    private final List<Path> modulepath;
    private final List<String> rootModules;
    private final Map<Path, Path> roots = new HashMap<>();
    private final Map<Path, Map<String, Facts.Anchor>> indexed = new HashMap<>();

    BinarySources(Facts facts, List<Path> classpath, List<Path> modulepath, List<String> rootModules) throws IOException {
        this.facts = facts;
        this.classpath = classpath;
        this.modulepath = modulepath;
        this.rootModules = rootModules;
        if (!facts.linkedSources.isEmpty()) {
            var inputs = new ArrayList<>(classpath);
            inputs.addAll(modulepath);
            for (Path input : inputs) {
                Path canonical = input.toRealPath();
                if (facts.linkedSources.containsKey(canonical)) {
                    roots.put(input.toAbsolutePath().normalize(), canonical);
                    roots.put(canonical, canonical);
                }
            }
        }
    }

    Facts.Anchor target(Element element, Elements elements, Types types) {
        var file = elements.getFileObjectOf(element);
        if (file == null) return null;
        URI uri = file.toUri();
        Path binary;
        if (uri.getScheme().equals("jar")) {
            String entry = uri.getRawSchemeSpecificPart();
            int separator = entry.indexOf("!/");
            if (separator < 0) return null;
            binary = roots.get(Path.of(URI.create(entry.substring(0, separator))).toAbsolutePath().normalize());
        } else if (uri.getScheme().equals("file")) {
            Path selected = Path.of(uri).toAbsolutePath().normalize();
            Path root = roots.keySet().stream().filter(selected::startsWith)
                .max(java.util.Comparator.comparingInt(Path::getNameCount)).orElse(null);
            binary = roots.get(root);
        } else return null;
        if (binary == null || !facts.linkedSources.containsKey(binary)) return null;
        var declarations = indexed.get(binary);
        if (declarations == null) {
            try {
                declarations = index(binary, elements.getModuleOf(element).getQualifiedName().toString());
            } catch (IOException error) {
                facts.partial = true;
                declarations = Map.of();
            }
            indexed.put(binary, declarations);
        }
        String key = signature(element, elements, types);
        var target = key == null ? null : declarations.get(key);
        if (target != null) {
            facts.selectedBinaries.put(target.source() + ":" + target.range(), binary);
            var declaration = facts.declaration(target);
            if (declaration != null) facts.declaration(target, declaration.packageName(), declaration.member(), elements.getModuleOf(element).getQualifiedName().toString());
        }
        return target;
    }

    private Map<String, Facts.Anchor> index(Path binary, String module) throws IOException {
        var sources = facts.linkedSources.get(binary).stream()
            .filter(path -> JvmCollector.Language.JAVA.matches(path.getFileName().toString())).toList();
        var result = new HashMap<String, Facts.Anchor>();
        var kotlin = facts.linkedSources.get(binary).stream()
            .filter(path -> JvmCollector.Language.KOTLIN.matches(path.getFileName().toString())).toList();
        if (!kotlin.isEmpty() && facts.kotlinIndexer != null) {
            try { result.putAll(facts.kotlinIndexer.index(kotlin)); }
            catch (Exception error) { throw new IOException("Kotlin binary source compilation failed", error); }
        }
        if (sources.isEmpty()) return result;
        var compiler = ToolProvider.getSystemJavaCompiler();
        try (var files = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            files.setLocationFromPaths(StandardLocation.SOURCE_PATH, List.of());
            files.setLocationFromPaths(StandardLocation.CLASS_PATH, classpath);
            files.setLocationFromPaths(StandardLocation.MODULE_PATH, modulepath);
            var options = new ArrayList<>(List.of("-proc:none", "-implicit:none"));
            if (!rootModules.isEmpty()) options.addAll(List.of("--add-modules", String.join(",", rootModules)));
            if (!module.isEmpty()) {
                String roots = sources.stream().map(path -> path.getParent().toString())
                    .distinct().collect(java.util.stream.Collectors.joining(java.io.File.pathSeparator));
                options.addAll(List.of("--patch-module", module + "=" + roots));
            }
            boolean[] valid = {true};
            var task = (JavacTask) compiler.getTask(null, files, diagnostic -> {
                if (diagnostic.getKind() == Diagnostic.Kind.ERROR) valid[0] = false;
            }, options, null, files.getJavaFileObjectsFromPaths(sources));
            var units = new ArrayList<CompilationUnitTree>();
            task.parse().forEach(units::add);
            task.analyze();
            if (!valid[0]) { facts.partial = true; return Map.of(); }
            var trees = Trees.instance(task);
            for (var unit : units) {
                Integer source = facts.source(Path.of(unit.getSourceFile().toUri()));
                if (source == null) continue;
                new TreePathScanner<Void, Void>() {
                    @Override public Void visitMethod(com.sun.source.tree.MethodTree tree, Void unused) {
                        record(tree); return null;
                    }
                    @Override public Void visitVariable(com.sun.source.tree.VariableTree tree, Void unused) {
                        record(tree); return null;
                    }
                    @Override public Void visitClass(com.sun.source.tree.ClassTree tree, Void unused) {
                        record(tree); return super.visitClass(tree, unused);
                    }
                    private void record(Tree tree) {
                        Element element = trees.getElement(getCurrentPath());
                        long start = trees.getSourcePositions().getStartPosition(unit, tree);
                        long end = trees.getSourcePositions().getEndPosition(unit, tree);
                        if (element != null && start >= 0 && end > start && end <= Integer.MAX_VALUE) {
                            result.put(signature(element, task.getElements(), task.getTypes()),
                                new Facts.Anchor(source, new Facts.Range((int) start, (int) end)));
                            JavacFacts.declaration(facts, new Facts.Anchor(source, new Facts.Range((int) start, (int) end)), element, task.getElements());
                        }
                    }
                }.scan(unit, null);
            }
            return result;
        }
    }

    private static String signature(Element element, Elements elements, Types types) {
        if (element instanceof TypeElement type) return elements.getBinaryName(type).toString().replace('.', '/');
        if (!(element.getEnclosingElement() instanceof TypeElement type)) return null;
        String name = elements.getBinaryName(type).toString().replace('.', '/') + "/" + element.getSimpleName();
        if (element instanceof ExecutableElement method) {
            String parameters = method.getParameters().stream().map(value -> descriptor(value.asType(), elements, types))
                .collect(java.util.stream.Collectors.joining());
            return name + "(" + parameters + ")" + descriptor(method.getReturnType(), elements, types);
        }
        return name + ":" + descriptor(element.asType(), elements, types);
    }

    private static String descriptor(javax.lang.model.type.TypeMirror type, Elements elements, Types types) {
        var erased = types.erasure(type);
        return switch (erased.getKind()) {
            case VOID -> "V";
            case BOOLEAN -> "Z";
            case BYTE -> "B";
            case SHORT -> "S";
            case INT -> "I";
            case LONG -> "J";
            case CHAR -> "C";
            case FLOAT -> "F";
            case DOUBLE -> "D";
            case ARRAY -> "[" + descriptor(((javax.lang.model.type.ArrayType) erased).getComponentType(), elements, types);
            case DECLARED -> "L" + elements.getBinaryName((TypeElement) ((javax.lang.model.type.DeclaredType) erased).asElement()).toString().replace('.', '/') + ";";
            default -> throw new IllegalArgumentException("compiler type has no JVM descriptor");
        };
    }
}
