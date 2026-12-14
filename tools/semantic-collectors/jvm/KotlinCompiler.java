import java.nio.file.Path;
import java.util.List;

public interface KotlinCompiler {
    void collect(Facts facts, List<Path> paths, List<Path> classpath, List<Path> modulepath, List<String> rootModules,
        Path home, Path output,
        boolean stdlib, KotlinLanguageSettings settings, List<Path> commonSources) throws Exception;
}
