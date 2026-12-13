import com.google.gson.JsonObject;
import java.util.ArrayList;
import java.util.HashSet;
import java.io.IOException;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

final class JvmBindings {
    private static final int CHAIN_MAX = 64;
    private static final int DESCRIPTOR_BYTES_MAX = 1_000;
    private static final int FACTS_MAX = 16_384;
    private static final String DESCRIPTOR_FACT = "jvm.descriptor";
    private static final String GENERATED_SCOPE = "jvm/";
    private static String encoded(String value) {
        return URLEncoder.encode(value, StandardCharsets.UTF_8).replace("+", "%20").replace("%7E", "~");
    }
    private static String segments(String value, String delimiter) {
        return java.util.Arrays.stream(value.split(java.util.regex.Pattern.quote(delimiter)))
            .map(JvmBindings::encoded).collect(java.util.stream.Collectors.joining("/"));
    }
    private static String symbol(String value) {
        for (char character : "!$&'()*+,;=:@~".toCharArray()) value = value.replace(String.format("%%%02X", (int) character), Character.toString(character));
        return value;
    }
    private static String source(CollectorProtocol.Source source, Facts.Range range) throws IOException {
        if (source.key() == null) throw new IOException("missing admitted source key");
        return "rift://source?namespace=local&path=" + segments(source.key(), "/")
            + (range == null ? "" : "#" + range.start() + "-" + range.end());
    }
    static JsonObject emit(Facts facts, List<CollectorProtocol.Source> sources, List<SourceOffsets> offsets,
            JvmContext.Scope scope, List<Path> classpath, List<Path> modulepath, List<String> roots,
            Map<String, String> sourceModules) throws IOException {
        var selected = sources.getFirst();
        var settings = scope.kotlin();
        var kotlin = new JsonObject();
        kotlin.add("opt_ins", CollectorProtocol.JSON.toJsonTree(settings.optIns()));
        kotlin.addProperty("language_version", settings.languageVersion());
        kotlin.addProperty("api_version", settings.apiVersion());
        kotlin.addProperty("jvm_target", settings.jvmTarget());
        kotlin.add("friend_paths", CollectorProtocol.JSON.toJsonTree(settings.friendPaths().stream().map(Path::toString).toList()));
        var selectedBinding = Map.of(
            "jpms.graph", CollectorProtocol.JSON.toJson(Map.of("modulepath", modulepath.stream().map(Path::toString).toList(), "roots", roots, "sources", sourceModules)),
            "classpath.entries", CollectorProtocol.JSON.toJson(classpath.stream().map(Path::toString).toList()),
            "classloader", "application", "kotlin.settings", kotlin.toString());
        var declarations = new LinkedHashMap<String, Object>();
        var owners = new LinkedHashMap<Facts.Range, Object>();
        var generated = new LinkedHashMap<String, Object>();
        var claims = new ArrayList<Object>();
        int id = 0;
        for (var observation : facts.observations()) {
            var anchor = observation.target();
            if (anchor != null) {
                Object target = target(facts, anchor, sources, offsets, scope, selectedBinding);
                if (target != null) {
                    var physical = offsets.get(anchor.source()).bytes(anchor.range());
                    declarations.putIfAbsent(anchor.source() + ":" + physical, Map.of("unit", sources.get(anchor.source()).unit(), "range", physical, "target", target));
                }
            }
            if (observation.enclosing() != null) {
                var ownerAnchor = new Facts.Anchor(0, observation.enclosing());
                Object raw = target(facts, ownerAnchor, sources, offsets, scope, selectedBinding);
                if (raw != null) {
                    var target = CollectorProtocol.JSON.toJsonTree(raw).getAsJsonObject();
                    owners.putIfAbsent(observation.enclosing(), Map.of("candidate", target.get("candidate"), "symbol", target.get("symbol"), "source", target.get("scope"), "provider", "jvm", "member", facts.declaration(ownerAnchor).member()));
                }
            }
            if (facts.category == Facts.Category.CALLS && anchor != null && anchor.jvmCalls() != null && owners.containsKey(observation.enclosing())) {
                Object implementation = target(facts, anchor, sources, offsets, scope, selectedBinding);
                if (implementation != null) chain(anchor.jvmCalls(), CollectorProtocol.JSON.toJsonTree(implementation).getAsJsonObject(),
                    selected, offsets.getFirst().bytes(observation.occurrence()), owners.get(observation.enclosing()), id, generated, claims);
            }
            id++;
        }
        var contributions = new ArrayList<Object>(owners.values());
        contributions.addAll(generated.values());
        if (contributions.size() > FACTS_MAX) throw new IOException("compiler owner bound exceeded");
        return CollectorProtocol.JSON.toJsonTree(Map.of("unit", selected.unit(), "source", source(selected, null),
            "provider", "engine", "provider_revision", 1, "producer", Map.of("name", "jvm.compiler", "revision", "1"),
            "owners", contributions, "declarations", declarations.values(), "claims", claims)).getAsJsonObject();
    }
    private static String key(String value) {
        String encoded = encoded(value);
        for (char character : "/:@!$'()*,;=".toCharArray()) encoded = encoded.replace(String.format("%%%02X", (int) character), Character.toString(character));
        return encoded;
    }
    private static Object owner(JsonObject target) {
        return Map.of("candidate", target.get("candidate"), "symbol", target.get("symbol"), "source", target.get("scope"),
            "provider", "jvm", "member", target.getAsJsonObject("candidate").get("member"));
    }
    private static void chain(List<String> descriptors, JsonObject implementation, CollectorProtocol.Source selected,
            Facts.Range occurrence, Object authoredOwner, int id, Map<String, Object> generated, List<Object> claims) throws IOException {
        if (descriptors.size() < 2 || descriptors.size() > CHAIN_MAX || new HashSet<>(descriptors).size() != descriptors.size()
            || descriptors.stream().anyMatch(value -> value.isEmpty() || value.length() > DESCRIPTOR_BYTES_MAX || value.chars().anyMatch(Character::isISOControl)))
            throw new IOException("invalid emitted JVM call chain");
        var targets = new ArrayList<JsonObject>();
        String language = java.net.URI.create(implementation.get("symbol").getAsString()).getPath().split("/")[1];
        for (String descriptor : descriptors.subList(0, descriptors.size() - 1)) {
            int parameters = descriptor.indexOf('(');
            int memberAt = parameters < 0 ? -1 : descriptor.lastIndexOf('/', parameters);
            if (memberAt < 0) throw new IOException("JVM callable requires an emitted method descriptor and owner");
            String owner = descriptor.substring(0, memberAt), method = descriptor.substring(memberAt + 1, parameters);
            int packageAt = owner.lastIndexOf('/');
            String module = packageAt < 0 ? "" : owner.substring(0, packageAt);
            String type = owner.substring(packageAt + 1);
            String path = language + (module.isEmpty() ? "" : "/" + symbol(segments(module, "/"))) + "#" + symbol(encoded(type)) + "/" + symbol(encoded(method));
            var target = implementation.deepCopy();
            target.addProperty("symbol", "rift://symbol/" + path);
            var candidate = target.getAsJsonObject("candidate");
            if (!module.isEmpty()) candidate.addProperty("owner", "rift://symbol/local/~/" + path);
            candidate.addProperty("member", descriptor);
            candidate.getAsJsonObject("binding").addProperty(DESCRIPTOR_FACT, descriptor);
            String scope = "rift://source?namespace=local&key=" + key(GENERATED_SCOPE + selected.unit() + "/" + descriptor);
            target.addProperty("source", scope);
            target.addProperty("scope", scope);
            generated.putIfAbsent(scope, owner(target));
            targets.add(target);
        }
        targets.add(implementation);
        for (int index = 0; index < targets.size(); index++) {
            if (claims.size() == FACTS_MAX || generated.size() > FACTS_MAX) throw new IOException("compiler claim bound exceeded");
            Object selectedOwner = index == 0 ? authoredOwner : owner(targets.get(index - 1));
            String at = index == 0 ? source(selected, occurrence) : targets.get(index - 1).get("scope").getAsString();
            var row = Map.of("source", at, "key", "jvm." + id + "." + index, "owner", selectedOwner, "target", targets.get(index),
                "kind", "calls", "kinds", index == 0 ? List.of("calls") : List.of("calls", "aliases"),
                "provider", "engine", "provider_revision", 1, "producer", Map.of("name", "jvm.compiler", "revision", "1"), "derivation", "resolution");
            claims.add(Map.of("category", Facts.Category.CALLS, "occurrence", row));
        }
    }

    private static Object target(Facts facts, Facts.Anchor anchor, List<CollectorProtocol.Source> sources,
            List<SourceOffsets> offsets, JvmContext.Scope scope, Map<String, String> selectedBinding) throws IOException {
        var declaration = facts.declaration(anchor);
        if (declaration == null) return null;
        var source = sources.get(anchor.source());
        String language = JvmCollector.Language.JAVA.matches(source.filename()) ? "java" : "kotlin";
        String packagePath = segments(declaration.packageName(), ".");
        String member = segments(declaration.member(), "/");
        String path = language + (packagePath.isEmpty() ? "" : "/" + symbol(packagePath)) + "#" + symbol(member);
        var binding = new LinkedHashMap<String, String>(selectedBinding);
        binding.put("jpms.module", declaration.module().isEmpty() ? "<unnamed>" : declaration.module());
        for (var artifact : scope.artifacts()) if (Path.of(artifact.binary()).toRealPath().equals(facts.selectedBinaries.get(anchor.source() + ":" + anchor.range()))) {
            var coordinate = artifact.coordinate();
            if (coordinate != null) binding.put("maven.artifact", coordinate.group() + ":" + coordinate.name() + ":" + coordinate.extension() + ":" + coordinate.classifier() + ":" + coordinate.version());
            binding.put("classpath.entry", artifact.binary());
        }
        var range = offsets.get(anchor.source()).bytes(anchor.range());
        String physical = source(source, range);
        String owned = language + "/" + (packagePath.isEmpty() ? "@file/" + symbol(segments(source.key(), "/")) : symbol(packagePath)) + "#" + symbol(member);
        var candidate = Map.of("owner", "rift://symbol/local/~/" + owned, "binding", binding,
            "provider", "jvm", "member", declaration.member() + "@" + range.start() + "-" + range.end());
        return Map.of("candidate", candidate, "symbol", "rift://symbol/" + path, "source", physical, "scope", physical);
    }
}
