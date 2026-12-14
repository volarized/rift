import com.google.gson.annotations.SerializedName;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

public final class Facts {
    enum Category {
        @SerializedName("calls") CALLS,
        @SerializedName("references") REFERENCES,
        @SerializedName("imports") IMPORTS
    }

    record Range(int start, int end) {
        Range {
            if (start < 0 || end <= start) {
                throw new IllegalArgumentException("invalid source range");
            }
        }
    }

    record Anchor(int source, Range range, List<String> jvmCalls) {
        Anchor(int source, Range range) { this(source, range, null); }
    }

    record Observation(Range occurrence, Range enclosing, Anchor target) {}
    record Declaration(String packageName, String member, String module) {}
    final Map<String, Path> selectedBinaries = new HashMap<>();
    final Map<String, Declaration> declarations = new HashMap<>();
    void declaration(Anchor anchor, String packageName, String member, String module) {
        if (anchor == null || member.isEmpty()) return;
        String key = anchor.source() + ":" + anchor.range();
        declarations.put(key, new Declaration(packageName, member, module));
    }
    Declaration declaration(Anchor anchor) {
        return declarations.get(anchor.source() + ":" + anchor.range());
    }


    @FunctionalInterface interface BinaryIndexer {
        Map<String, Anchor> index(List<Path> sources) throws Exception;
    }

    BinaryIndexer kotlinIndexer;
    boolean captureBinary;
    final Map<String, Anchor> binaryDeclarations = new HashMap<>();
    final Map<String, Set<String>> binaryAliases = new HashMap<>();

    void binaryAlias(String from, String to) {
        var calls = binaryAliases.computeIfAbsent(from, unused -> new HashSet<>());
        calls.add(to);
    }

    Map<String, Anchor> binaryTargets() {
        var result = new HashMap<>(binaryDeclarations);
        while (true) {
            boolean changed = false;
            for (var entry : binaryAliases.entrySet()) {
                var calls = entry.getValue().stream().filter(result::containsKey).sorted().toList();
                if (calls.size() != 1) continue;
                String call = calls.getFirst();
                Anchor target = result.get(call);
                var chain = new ArrayList<String>();
                chain.add(entry.getKey());
                if (target.jvmCalls() == null) chain.add(call); else chain.addAll(target.jvmCalls());
                if (new HashSet<>(chain).size() != chain.size()) continue;
                var selected = new Anchor(target.source(), target.range(), List.copyOf(chain));
                if (!selected.equals(result.put(entry.getKey(), selected))) changed = true;
            }
            if (!changed) break;
        }
        return Map.copyOf(result);
    }
    final Category category;
    final Map<Path, Integer> sources = new HashMap<>();
    final Map<Path, List<Path>> linkedSources = new HashMap<>();
    private final Set<Observation> seen = new HashSet<>();
    private final List<Observation> observations = new ArrayList<>();
    private final Map<Range, Integer> runtime = new HashMap<>();
    boolean partial;

    Facts(Category category, List<Path> paths) {
        this.category = category;
        for (int index = 0; index < paths.size(); index++) {
            sources.put(paths.get(index).toAbsolutePath().normalize(), index);
        }
    }

    Integer source(Path path) {
        return sources.get(path.toAbsolutePath().normalize());
    }

    void add(Range occurrence, Range enclosing, Anchor target) {
        if (occurrence == null) {
            return;
        }
        if (enclosing != null &&
            (enclosing.start() > occurrence.start() || enclosing.end() < occurrence.end())) {
            enclosing = null;
        }
        var fact = new Observation(occurrence, enclosing, target);
        if (seen.contains(fact)) {
            return;
        }
        seen.add(fact);
        observations.add(fact);
    }

    void awaitRuntime(Range occurrence, Range enclosing) {
        int index = observations.size();
        add(occurrence, enclosing, null);
        if (observations.size() > index) runtime.putIfAbsent(occurrence, index);
    }

    boolean hasPendingRuntime() {
        return !runtime.isEmpty();
    }

    void resolveRuntime(Range occurrence, Anchor target) {
        if (target == null) return;
        Integer index = runtime.remove(occurrence);
        if (index == null) return;
        var previous = observations.get(index);
        var resolved = new Observation(occurrence, previous.enclosing(), target);
        observations.set(index, resolved);
        seen.remove(previous);
        seen.add(resolved);
    }

    List<Observation> observations() {
        observations.sort(Comparator
            .comparingInt((Observation fact) -> fact.occurrence().start())
            .thenComparingInt(fact -> fact.occurrence().end()));
        return observations;
    }
}
