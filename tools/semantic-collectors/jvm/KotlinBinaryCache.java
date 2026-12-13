import java.io.IOException;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

// One worker serves an immutable admitted inventory; source indices change with the selected file.
final class KotlinBinaryCache {
    private static final int COMPILATIONS_MAX = 512;
    record Key(JvmContext.Scope scope, List<String> units, List<Path> classpath) {}
    private record Entry(String descriptor, String unit, Facts.Range range, List<String> calls, Facts.Declaration declaration) {}
    private record Compilation(List<Entry> entries, boolean partial) {}
    @FunctionalInterface interface Compiler { Facts compile() throws Exception; }
    private final Map<Key, Compilation> compiled = new HashMap<>();

    Map<String, Facts.Anchor> index(Key key, Facts facts, Map<String, Path> units,
            List<CollectorProtocol.Source> sources, Compiler compiler) throws Exception {
        var retained = compiled.get(key);
        if (retained == null) {
            if (compiled.size() == COMPILATIONS_MAX) throw new IOException("linked Kotlin compilation bound exceeded");
            var result = compiler.compile();
            var entries = new ArrayList<Entry>();
            for (var entry : result.binaryTargets().entrySet()) {
                var target = entry.getValue();
                entries.add(new Entry(entry.getKey(), sources.get(target.source()).unit(), target.range(), target.jvmCalls(), result.declaration(target)));
            }
            retained = new Compilation(List.copyOf(entries), result.partial);
            compiled.put(key, retained);
        }
        facts.partial |= retained.partial();
        var targets = new HashMap<String, Facts.Anchor>();
        for (var entry : retained.entries()) {
            Path path = units.get(entry.unit());
            Integer source = path == null ? null : facts.source(path);
            if (source == null) throw new IOException("linked Kotlin source is outside the admitted inventory");
            var target = new Facts.Anchor(source, entry.range(), entry.calls());
            var declaration = entry.declaration();
            if (declaration != null) facts.declaration(target, declaration.packageName(), declaration.member(), declaration.module());
            targets.put(entry.descriptor(), target);
        }
        return Map.copyOf(targets);
    }
}
