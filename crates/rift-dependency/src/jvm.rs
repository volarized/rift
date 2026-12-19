//! Maven and Gradle project files.

use std::path::Path;

use rift_protocol::read::ProjectPath;

use crate::manifest::read_static_file;
use crate::resolver::StaticInputs;
use crate::stdlib::{LanguageVersion, LanguageVersionKind};

/// Files read for Java and Kotlin declarations, in file order within each source.
pub(crate) const VERSION_FILES: [&str; 7] = [
    JvmBuildFile::GradleBuild.name(),
    JvmBuildFile::GradleKotlinBuild.name(),
    JvmBuildFile::GradleSettings.name(),
    JvmBuildFile::GradleKotlinSettings.name(),
    JvmBuildFile::MavenPom.name(),
    ".java-version",
    ".sdkmanrc",
];

/// The Kotlin library and the JDK versions declared by project files.
pub(crate) struct JvmVersions {
    pub java: Option<LanguageVersion>,
    pub kotlin: Option<LanguageVersion>,
    pub kotlin_jdk: Option<LanguageVersion>,
}

/// Reads declarations as text. No Gradle, Maven, or JVM process runs.
pub(crate) fn declared_versions(
    root: &Path,
    inputs: &mut dyn StaticInputs,
    watched: &mut Vec<ProjectPath>,
) -> JvmVersions {
    let files: Vec<_> = VERSION_FILES
        .into_iter()
        .map(|file| {
            watched.push(ProjectPath(file.to_owned()));
            let text = read_static_file(root, file, inputs)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default();
            (file, text)
        })
        .collect();
    versions_from_text(&files)
}

fn versions_from_text(files: &[(&str, String)]) -> JvmVersions {
    let mut java = Vec::new();
    let mut kotlin = Vec::new();
    let mut kotlin_jdk = Vec::new();
    for (file, text) in files {
        if JvmBuildFile::from_name(file).is_some_and(|file| file.system() == JvmBuildSystem::Gradle)
        {
            gradle_versions(file, text, &mut java, &mut kotlin, &mut kotlin_jdk);
        } else if *file == "pom.xml" {
            maven_versions(file, text, &mut java, &mut kotlin, &mut kotlin_jdk);
        } else if *file == ".java-version" {
            if let Some(value) = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
            {
                let value = value.split('#').next().unwrap_or_default().trim();
                collect(&mut java, 7, version_kind(value), value, file);
            }
        } else if *file == ".sdkmanrc" {
            for line in text.lines() {
                if let Some(("java", value)) = line
                    .split('#')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .split_once('=')
                    .map(|(key, value)| (key.trim(), value.trim()))
                {
                    let value = value.rsplit_once('-').map_or(value, |(version, _)| version);
                    collect(&mut java, 8, version_kind(value), value, file);
                }
            }
        }
    }
    let java = first(java);
    JvmVersions {
        kotlin_jdk: first(kotlin_jdk).or_else(|| java.clone()),
        java,
        kotlin: first(kotlin),
    }
}

type Declarations = Vec<(u8, LanguageVersion)>;

fn gradle_versions(
    file: &str,
    text: &str,
    java: &mut Declarations,
    kotlin: &mut Declarations,
    kotlin_jdk: &mut Declarations,
) {
    let tokens = gradle_tokens(text);
    for (path, value) in gradle_values(&tokens) {
        let rank = if path.ends_with("options.release") {
            Some((0, LanguageVersionKind::Version))
        } else if path.ends_with("toolchain.languageVersion")
            || path.ends_with("jvmToolchain")
            || path.ends_with("jvmToolchain.languageVersion")
        {
            Some((2, version_kind(&value)))
        } else if path.ends_with("sourceCompatibility") {
            Some((5, LanguageVersionKind::Minimum))
        } else {
            None
        };
        if let Some((rank, kind)) = rank {
            collect(java, rank, kind, &value, file);
        }
        if path.ends_with("jvmToolchain") || path.ends_with("jvmToolchain.languageVersion") {
            collect(kotlin_jdk, 2, version_kind(&value), &value, file);
        }
    }
    for (index, token) in tokens.iter().enumerate() {
        if let Some(value) = literal(token).and_then(|word| word.strip_prefix("-Xjdk-release=")) {
            collect(kotlin_jdk, 0, LanguageVersionKind::Version, value, file);
        }
        if let Some(value) =
            literal(token).and_then(|word| word.strip_prefix("org.jetbrains.kotlin:kotlin-stdlib:"))
        {
            collect(kotlin, 0, version_kind(value), value, file);
        }
        if token == "kotlin" && tokens.get(index + 1).is_some_and(|t| t == "(") {
            let name = tokens.get(index + 2).and_then(|t| literal(t));
            if name.is_some_and(|name| name.starts_with("stdlib")) {
                let version = tokens
                    .get(index + 3)
                    .filter(|token| *token == ",")
                    .and_then(|_| {
                        let next = if tokens
                            .get(index + 4)
                            .is_some_and(|token| token == "version")
                        {
                            index + 6
                        } else {
                            index + 4
                        };
                        tokens.get(next).and_then(|token| literal(token))
                    });
                if let Some(value) = version.or_else(|| following_version(&tokens, index + 3)) {
                    collect(kotlin, 0, version_kind(value), value, file);
                }
            } else if let Some(value) = following_version(&tokens, index + 3) {
                collect(kotlin, 1, version_kind(value), value, file);
            }
        }
        if token == "id"
            && tokens.get(index + 1).is_some_and(|t| t == "(")
            && tokens
                .get(index + 2)
                .and_then(|t| literal(t))
                .is_some_and(|name| name.starts_with("org.jetbrains.kotlin."))
            && let Some(value) = following_version(&tokens, index + 3)
        {
            collect(kotlin, 1, version_kind(value), value, file);
        }
        // Groovy also permits `id 'org.jetbrains.kotlin.jvm' version '...'`.
        if token == "id"
            && tokens
                .get(index + 1)
                .and_then(|t| literal(t))
                .is_some_and(|name| name.starts_with("org.jetbrains.kotlin."))
            && let Some(value) = following_version(&tokens, index + 2)
        {
            collect(kotlin, 1, version_kind(value), value, file);
        }
    }
}

fn maven_versions(
    file: &str,
    text: &str,
    java: &mut Declarations,
    kotlin: &mut Declarations,
    kotlin_jdk: &mut Declarations,
) {
    let nodes = xml_nodes(text);
    for (index, node) in nodes.iter().enumerate() {
        let value = resolve_property(&nodes, node.text.trim());
        let rank = match node.name.as_str() {
            "maven.compiler.release" if project_property(&nodes, index) => {
                Some((1, LanguageVersionKind::Version))
            }
            "maven.compiler.source" if project_property(&nodes, index) => {
                Some((6, LanguageVersionKind::Minimum))
            }
            "release" if in_plugin(&nodes, index, "maven-compiler-plugin") => {
                Some((0, LanguageVersionKind::Version))
            }
            "source" if in_plugin(&nodes, index, "maven-compiler-plugin") => {
                Some((5, LanguageVersionKind::Minimum))
            }
            "version"
                if parent_is(&nodes, index, "jdkToolchain")
                    && in_plugin(&nodes, index, "maven-compiler-plugin") =>
            {
                Some((3, version_kind(&value)))
            }
            "version"
                if parent_is(&nodes, index, "jdk")
                    && in_plugin(&nodes, index, "maven-toolchains-plugin") =>
            {
                Some((4, version_kind(&value)))
            }
            _ => None,
        };
        if let Some((rank, kind)) = rank {
            collect(java, rank, kind, &value, file);
        }
        if node.name == "jdkRelease" && in_plugin(&nodes, index, "kotlin-maven-plugin") {
            collect(kotlin_jdk, 0, LanguageVersionKind::Version, &value, file);
        } else if node.name == "kotlin.compiler.jdkRelease" && project_property(&nodes, index) {
            collect(kotlin_jdk, 1, LanguageVersionKind::Version, &value, file);
        }
        if node.name == "version" {
            if sibling_is(&nodes, index, "artifactId", "kotlin-stdlib")
                && sibling_is(&nodes, index, "groupId", "org.jetbrains.kotlin")
            {
                collect(kotlin, 0, version_kind(&value), &value, file);
            } else if sibling_is(&nodes, index, "artifactId", "kotlin-maven-plugin")
                && sibling_is(&nodes, index, "groupId", "org.jetbrains.kotlin")
            {
                collect(kotlin, 1, version_kind(&value), &value, file);
            }
        }
    }
}

fn collect(
    values: &mut Vec<(u8, LanguageVersion)>,
    rank: u8,
    kind: LanguageVersionKind,
    value: &str,
    file: &str,
) {
    let value = value.trim();
    if value.is_empty()
        || value.contains(['$', '<', '>'])
        || !value.bytes().any(|byte| byte.is_ascii_digit())
    {
        return;
    }
    values.push((
        rank,
        LanguageVersion {
            kind,
            value: value.to_owned(),
            file: Some(ProjectPath(file.to_owned())),
        },
    ));
}

fn first(values: Vec<(u8, LanguageVersion)>) -> Option<LanguageVersion> {
    values
        .into_iter()
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, version)| version)
}

fn version_kind(value: &str) -> LanguageVersionKind {
    if value.contains(['[', ']', '(', ')', ',', '*']) || value.ends_with('+') {
        LanguageVersionKind::Requirement
    } else {
        LanguageVersionKind::Version
    }
}

fn literal(token: &str) -> Option<&str> {
    token.strip_prefix('\'')
}

fn following_version(tokens: &[String], start: usize) -> Option<&str> {
    let mut index = start;
    if tokens.get(index)? == ")" {
        index += 1;
    }
    if tokens.get(index)? != "version" {
        return None;
    }
    index += 1;
    if tokens.get(index)? == "(" {
        index += 1;
    }
    literal(tokens.get(index)?)
}

fn gradle_tokens(text: &str) -> Vec<String> {
    let mut chars = text.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'/') {
            for ch in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
        } else if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
        } else if ch == '\'' || ch == '"' {
            let mut word = String::from("'");
            while let Some(next) = chars.next() {
                if next == ch {
                    break;
                }
                if next == '\\' {
                    if let Some(escaped) = chars.next() {
                        word.push(escaped);
                    }
                } else {
                    word.push(next);
                }
            }
            tokens.push(word);
        } else if ch.is_alphanumeric() || ch == '_' {
            let mut word = String::from(ch);
            while chars
                .peek()
                .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.'))
            {
                word.push(chars.next().expect("peeked character"));
            }
            tokens.push(word);
        } else {
            tokens.push(ch.to_string());
        }
    }
    tokens
}

fn gradle_values(tokens: &[String]) -> Vec<(String, String)> {
    let mut scopes = Vec::new();
    let mut values = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token == "{" {
            scopes.push(
                index
                    .checked_sub(1)
                    .map_or("", |previous| tokens[previous].as_str()),
            );
        } else if token == "}" {
            scopes.pop();
        } else if !token.starts_with('\'') && token.chars().next().is_some_and(char::is_alphabetic)
        {
            let key = token.strip_suffix(".set").unwrap_or(token);
            let mut next = index + 1;
            if tokens.get(next).is_some_and(|t| t == "=" || t == "(") {
                next += 1;
            }
            let Some(token) = tokens.get(next) else {
                continue;
            };
            let value = if token == "JavaLanguageVersion.of" || token == "JavaVersion.toVersion" {
                tokens
                    .get(next + 2)
                    .map(|t| literal(t).unwrap_or(t).to_owned())
            } else if let Some(value) = token.strip_prefix("JavaVersion.VERSION_") {
                Some(value.replace('_', "."))
            } else if let Some(value) = literal(token) {
                Some(value.to_owned())
            } else if token
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
            {
                Some(token.clone())
            } else {
                None
            };
            if let Some(value) = value {
                values.push((
                    scopes
                        .iter()
                        .copied()
                        .chain([key])
                        .collect::<Vec<_>>()
                        .join("."),
                    value,
                ));
            }
        }
    }
    values
}

struct XmlNode {
    name: String,
    text: String,
    parent: Option<usize>,
}

fn xml_nodes(mut text: &str) -> Vec<XmlNode> {
    let mut nodes: Vec<XmlNode> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    while let Some((before, after)) = text.split_once('<') {
        if let Some(&index) = stack.last() {
            nodes[index].text.push_str(before);
        }
        if let Some(comment) = after.strip_prefix("!--") {
            let Some((_, rest)) = comment.split_once("-->") else {
                break;
            };
            text = rest;
            continue;
        }
        let Some((tag, rest)) = after.split_once('>') else {
            break;
        };
        text = rest;
        if tag.starts_with('/') {
            stack.pop();
        } else if !tag.starts_with(['?', '!']) {
            let name = tag
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .trim_end_matches('/');
            let index = nodes.len();
            nodes.push(XmlNode {
                name: name.to_owned(),
                text: String::new(),
                parent: stack.last().copied(),
            });
            if !tag.ends_with('/') {
                stack.push(index);
            }
        }
    }
    nodes
}

fn parent_is(nodes: &[XmlNode], index: usize, name: &str) -> bool {
    nodes[index]
        .parent
        .is_some_and(|parent| nodes[parent].name == name)
}

fn project_property(nodes: &[XmlNode], index: usize) -> bool {
    nodes[index].parent.is_some_and(|parent| {
        nodes[parent].name == "properties" && parent_is(nodes, parent, "project")
    })
}

fn sibling_is(nodes: &[XmlNode], index: usize, name: &str, text: &str) -> bool {
    nodes.iter().any(|node| {
        node.parent == nodes[index].parent && node.name == name && node.text.trim() == text
    })
}

fn in_plugin(nodes: &[XmlNode], mut index: usize, artifact: &str) -> bool {
    while let Some(parent) = nodes[index].parent {
        if nodes[parent].name == "plugin" {
            return nodes.iter().any(|node| {
                node.parent == Some(parent)
                    && node.name == "artifactId"
                    && node.text.trim() == artifact
            });
        }
        index = parent;
    }
    false
}

fn resolve_property(nodes: &[XmlNode], value: &str) -> String {
    let mut value = value;
    for _ in 0..8 {
        let Some(name) = value.strip_prefix("${").and_then(|v| v.strip_suffix('}')) else {
            break;
        };
        let Some((_, node)) = nodes
            .iter()
            .enumerate()
            .find(|(index, node)| node.name == name && project_property(nodes, *index))
        else {
            break;
        };
        value = node.text.trim();
    }
    value.to_owned()
}

/// One JVM build system recognized by its project files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JvmBuildSystem {
    /// A Maven project declared by a POM.
    Maven,
    /// A Gradle project declared by a settings or build script.
    Gradle,
}

/// One file that identifies a Maven or Gradle project directory.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum JvmBuildFile {
    /// Gradle settings in Groovy.
    GradleSettings,
    /// Gradle settings in Kotlin.
    GradleKotlinSettings,
    /// Maven project object model.
    MavenPom,
    /// Gradle build script in Groovy.
    GradleBuild,
    /// Gradle build script in Kotlin.
    GradleKotlinBuild,
}

impl JvmBuildFile {
    /// Recognized filenames in detection order.
    const ALL: [Self; 5] = [
        Self::GradleSettings,
        Self::GradleKotlinSettings,
        Self::MavenPom,
        Self::GradleBuild,
        Self::GradleKotlinBuild,
    ];

    /// Classifies an exact filename from the captured source inventory.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|file| file.name() == name)
    }

    /// Exact project filename.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::GradleSettings => "settings.gradle",
            Self::GradleKotlinSettings => "settings.gradle.kts",
            Self::MavenPom => "pom.xml",
            Self::GradleBuild => "build.gradle",
            Self::GradleKotlinBuild => "build.gradle.kts",
        }
    }

    /// Build system that reads this file.
    #[must_use]
    pub const fn system(self) -> JvmBuildSystem {
        match self {
            Self::MavenPom => JvmBuildSystem::Maven,
            _ => JvmBuildSystem::Gradle,
        }
    }

    /// Whether this file specifies the root of a Gradle build.
    #[must_use]
    pub const fn is_gradle_settings(self) -> bool {
        matches!(self, Self::GradleSettings | Self::GradleKotlinSettings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::RecordedInspector;

    const ROOT: &str = "/work/example-project";

    fn read(files: &[(&str, &str)]) -> JvmVersions {
        let mut inputs = RecordedInspector::default();
        for (file, text) in files {
            inputs = inputs.with_file(format!("{ROOT}/{file}"), *text);
        }
        let mut watched = Vec::new();
        let versions = declared_versions(Path::new(ROOT), &mut inputs, &mut watched);
        assert_eq!(
            watched,
            VERSION_FILES.map(|file| ProjectPath(file.to_owned()))
        );
        versions
    }

    fn declared(value: &str, file: &str, kind: LanguageVersionKind) -> LanguageVersion {
        LanguageVersion {
            kind,
            value: value.to_owned(),
            file: Some(ProjectPath(file.to_owned())),
        }
    }

    fn pom_plugin(artifact: &str, configuration: &str) -> String {
        format!(
            "<project><build><plugins><plugin><artifactId>{artifact}</artifactId><configuration>{configuration}</configuration></plugin></plugins></build></project>"
        )
    }

    #[test]
    fn java_gradle_release_precedes_toolchain_and_source() {
        for (file, text) in [
            (
                "build.gradle.kts",
                "tasks.withType<JavaCompile> { options.release.set(17) }; java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }; sourceCompatibility = JavaVersion.VERSION_11",
            ),
            (
                "build.gradle",
                "tasks.withType(JavaCompile) { options.release = 17 }; java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }; sourceCompatibility = '11'",
            ),
        ] {
            assert_eq!(
                read(&[(file, text)]).java,
                Some(declared("17", file, LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn first_build_file_wins_for_same_declaration() {
        assert_eq!(
            read(&[
                ("build.gradle", "options.release = 17"),
                ("build.gradle.kts", "options.release.set(21)"),
            ])
            .java,
            Some(declared("17", "build.gradle", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn java_maven_release_precedes_property_and_toolchain() {
        let pom = pom_plugin("maven-compiler-plugin", "<release>17</release><jdkToolchain><version>21</version></jdkToolchain>")
            .replace("</project>", "<properties><maven.compiler.release>11</maven.compiler.release></properties></project>");
        assert_eq!(
            read(&[("pom.xml", &pom)]).java,
            Some(declared("17", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn java_maven_release_property_precedes_gradle_toolchain() {
        assert_eq!(read(&[
            ("pom.xml", "<project><properties><maven.compiler.release>17</maven.compiler.release></properties></project>"),
            ("build.gradle.kts", "java { toolchain { languageVersion.set(JavaLanguageVersion.of(21)) } }"),
        ]).java, Some(declared("17", "pom.xml", LanguageVersionKind::Version)));
    }

    #[test]
    fn java_gradle_toolchain_precedes_source_and_pins() {
        for file in ["build.gradle", "build.gradle.kts"] {
            assert_eq!(read(&[
                (file, "java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }; sourceCompatibility = '17'"),
                (".java-version", "11"),
            ]).java, Some(declared("21", file, LanguageVersionKind::Version)));
        }
    }

    #[test]
    fn java_maven_compiler_toolchain_precedes_toolchains_plugin() {
        let pom = pom_plugin(
            "maven-compiler-plugin",
            "<jdkToolchain><version>21</version></jdkToolchain>",
        ).replace("</plugins>", "<plugin><artifactId>maven-toolchains-plugin</artifactId><configuration><toolchains><jdk><version>17</version></jdk></toolchains></configuration></plugin></plugins>");
        assert_eq!(
            read(&[("pom.xml", &pom), (".java-version", "17")]).java,
            Some(declared("21", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn java_maven_toolchains_plugin_keeps_range() {
        let pom = pom_plugin(
            "maven-toolchains-plugin",
            "<toolchains><jdk><version>[17,23)</version></jdk></toolchains>",
        );
        assert_eq!(
            read(&[("pom.xml", &pom), (".java-version", "11")]).java,
            Some(declared(
                "[17,23)",
                "pom.xml",
                LanguageVersionKind::Requirement
            ))
        );
    }

    #[test]
    fn java_gradle_source_is_minimum_before_pins() {
        for text in [
            "sourceCompatibility = JavaVersion.VERSION_1_8",
            "java { sourceCompatibility = '1.8' }",
            "sourceCompatibility JavaVersion.VERSION_1_8",
        ] {
            assert_eq!(
                read(&[("build.gradle", text), (".java-version", "21")]).java,
                Some(declared(
                    "1.8",
                    "build.gradle",
                    LanguageVersionKind::Minimum
                ))
            );
        }
    }

    #[test]
    fn java_maven_source_is_minimum() {
        for pom in [
            pom_plugin("maven-compiler-plugin", "<source>17</source>"),
            "<project><properties><maven.compiler.source>17</maven.compiler.source></properties></project>".to_owned(),
        ] {
            assert_eq!(read(&[("pom.xml", &pom), (".java-version", "21")]).java, Some(declared("17", "pom.xml", LanguageVersionKind::Minimum)));
        }
    }

    #[test]
    fn java_version_file_precedes_sdkman() {
        assert_eq!(
            read(&[
                (".java-version", "# JDK\n21.0.2 # selected\n"),
                (".sdkmanrc", "java=17.0.10-tem")
            ])
            .java,
            Some(declared(
                "21.0.2",
                ".java-version",
                LanguageVersionKind::Version
            ))
        );
    }

    #[test]
    fn java_sdkman_version_strips_vendor() {
        assert_eq!(
            read(&[(
                ".sdkmanrc",
                "# tools\njava = 21.0.2-tem # JDK\nkotlin=2.1.0"
            )])
            .java,
            Some(declared(
                "21.0.2",
                ".sdkmanrc",
                LanguageVersionKind::Version
            ))
        );
    }

    #[test]
    fn kotlin_gradle_stdlib_precedes_plugin() {
        for text in [
            "plugins { kotlin(\"jvm\") version \"2.1.0\" }; dependencies { implementation(\"org.jetbrains.kotlin:kotlin-stdlib:2.0.21\") }",
            "plugins { id 'org.jetbrains.kotlin.jvm' version '2.1.0' }; dependencies { implementation(kotlin(\"stdlib\", \"2.0.21\")) }",
            "plugins { id(\"org.jetbrains.kotlin.jvm\") version \"2.1.0\" }; dependencies { implementation(kotlin(\"stdlib\", version = \"2.0.21\")) }",
        ] {
            assert_eq!(
                read(&[("build.gradle.kts", text)]).kotlin,
                Some(declared(
                    "2.0.21",
                    "build.gradle.kts",
                    LanguageVersionKind::Version
                ))
            );
        }
    }

    #[test]
    fn kotlin_maven_stdlib_resolves_property_before_plugin() {
        let pom = "<project><properties><kotlin.version>2.0.21</kotlin.version></properties><dependencies><dependency><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-stdlib</artifactId><version>${kotlin.version}</version></dependency></dependencies><build><plugins><plugin><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-maven-plugin</artifactId><version>2.1.0</version></plugin></plugins></build></project>";
        assert_eq!(
            read(&[("pom.xml", pom)]).kotlin,
            Some(declared("2.0.21", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn kotlin_gradle_plugin_version() {
        for text in [
            "plugins { kotlin(\"jvm\") version \"2.1.0\" }",
            "plugins { id(\"org.jetbrains.kotlin.jvm\") version(\"2.1.0\") }",
            "plugins { id 'org.jetbrains.kotlin.jvm' version '2.1.0' }",
        ] {
            assert_eq!(
                read(&[("build.gradle", text)]).kotlin,
                Some(declared(
                    "2.1.0",
                    "build.gradle",
                    LanguageVersionKind::Version
                ))
            );
        }
    }

    #[test]
    fn kotlin_settings_plugin_version_keeps_file() {
        for file in ["settings.gradle", "settings.gradle.kts"] {
            assert_eq!(
                read(&[(
                    file,
                    "pluginManagement { plugins { kotlin(\"jvm\") version \"2.1.0\" } }"
                )])
                .kotlin,
                Some(declared("2.1.0", file, LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn kotlin_maven_plugin_version() {
        let pom = "<project><build><plugins><plugin><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-maven-plugin</artifactId><version>2.1.0</version></plugin></plugins></build></project>";
        assert_eq!(
            read(&[("pom.xml", pom)]).kotlin,
            Some(declared("2.1.0", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn kotlin_gradle_jdk_release_precedes_toolchain_and_java_release() {
        for (file, arguments) in [
            (
                "build.gradle.kts",
                "compilerOptions { freeCompilerArgs.add(\"-Xjdk-release=17\") }",
            ),
            (
                "build.gradle.kts",
                "compilerOptions { freeCompilerArgs.set(listOf(\"-Xjdk-release=17\")) }",
            ),
            (
                "build.gradle",
                "kotlinOptions { freeCompilerArgs = ['-Xjdk-release=17'] }",
            ),
            ("build.gradle", "compilerArgs = ['-Xjdk-release=17']"),
        ] {
            let text = format!(
                "kotlin {{ {arguments}; jvmToolchain(21) }}; tasks.withType<JavaCompile> {{ options.release = 11 }}"
            );
            assert_eq!(
                read(&[(file, &text)]).kotlin_jdk,
                Some(declared("17", file, LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn kotlin_maven_jdk_release_precedes_property_and_java_order() {
        let pom = pom_plugin("kotlin-maven-plugin", "<jdkRelease>17</jdkRelease>");
        let pom = pom.replace("<project>", "<project><properties><kotlin.compiler.jdkRelease>11</kotlin.compiler.jdkRelease></properties>");
        assert_eq!(
            read(&[("pom.xml", &pom), (".java-version", "21")]).kotlin_jdk,
            Some(declared("17", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn kotlin_maven_jdk_release_property_precedes_toolchain_and_java_order() {
        assert_eq!(
            read(&[
                ("pom.xml", "<project><properties><kotlin.compiler.jdkRelease>17</kotlin.compiler.jdkRelease></properties></project>"),
                ("build.gradle.kts", "kotlin { jvmToolchain(21) }; options.release = 11"),
            ]).kotlin_jdk,
            Some(declared("17", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn java_kotlin_jvm_toolchain_precedes_source_and_pins() {
        for toolchain in [
            "jvmToolchain(21)",
            "jvmToolchain 21",
            "jvmToolchain { languageVersion.set(JavaLanguageVersion.of(21)) }",
        ] {
            let text = format!("kotlin {{ {toolchain} }}; sourceCompatibility = '17'");
            assert_eq!(
                read(&[("build.gradle", &text), (".java-version", "11")]).java,
                Some(declared("21", "build.gradle", LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn java_maven_project_properties_win_over_profile_properties() {
        for (name, kind) in [
            ("maven.compiler.release", LanguageVersionKind::Version),
            ("maven.compiler.source", LanguageVersionKind::Minimum),
        ] {
            let pom = format!(
                "<project><profiles><profile><properties><{name}>11</{name}></properties></profile></profiles><properties><{name}>17</{name}></properties></project>"
            );
            assert_eq!(
                read(&[("pom.xml", &pom)]).java,
                Some(declared("17", "pom.xml", kind))
            );
        }
    }

    #[test]
    fn maven_property_references_use_project_properties() {
        let pom = pom_plugin("maven-compiler-plugin", "<release>${java.version}</release>")
            .replace("<project>", "<project><profiles><profile><properties><java.version>11</java.version></properties></profile></profiles><properties><java.version>17</java.version></properties>");
        assert_eq!(
            read(&[("pom.xml", &pom)]).java,
            Some(declared("17", "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn kotlin_jvm_toolchain_precedes_java_order() {
        for toolchain in [
            "jvmToolchain(21)",
            "jvmToolchain { languageVersion.set(JavaLanguageVersion.of(21)) }",
        ] {
            let text = format!(
                "kotlin {{ {toolchain} }}; tasks.withType<JavaCompile> {{ options.release.set(17) }}"
            );
            let versions = read(&[("build.gradle.kts", &text)]);
            assert_eq!(
                versions.kotlin_jdk,
                Some(declared(
                    "21",
                    "build.gradle.kts",
                    LanguageVersionKind::Version
                ))
            );
            assert_eq!(
                versions.java,
                Some(declared(
                    "17",
                    "build.gradle.kts",
                    LanguageVersionKind::Version
                ))
            );
        }
    }

    #[test]
    fn kotlin_jdk_follows_java_order_without_kotlin_setting() {
        let versions = read(&[(".java-version", "21")]);
        assert_eq!(versions.kotlin_jdk, versions.java);
        assert_eq!(
            versions.java,
            Some(declared(
                "21",
                ".java-version",
                LanguageVersionKind::Version
            ))
        );
    }

    #[test]
    fn unreadable_declarations_fall_through_to_pin() {
        let versions = read(&[
            (
                "build.gradle.kts",
                "// options.release.set(11)\n/* kotlin { jvmToolchain(17) } */\njava { toolchain { languageVersion.set(requestedVersion) } }",
            ),
            (
                "pom.xml",
                "<project><!-- <properties><maven.compiler.release>11</maven.compiler.release></properties> --><properties><maven.compiler.release>${release}</maven.compiler.release></properties></project>",
            ),
            (".java-version", "21"),
        ]);
        assert_eq!(
            versions.java,
            Some(declared(
                "21",
                ".java-version",
                LanguageVersionKind::Version
            ))
        );
    }

    #[test]
    fn classifies_exact_build_filenames() {
        for (name, expected, settings) in [
            ("pom.xml", JvmBuildSystem::Maven, false),
            ("settings.gradle", JvmBuildSystem::Gradle, true),
            ("settings.gradle.kts", JvmBuildSystem::Gradle, true),
            ("build.gradle", JvmBuildSystem::Gradle, false),
            ("build.gradle.kts", JvmBuildSystem::Gradle, false),
        ] {
            let marker = JvmBuildFile::from_name(name).expect("known build file");
            assert_eq!(marker.system(), expected);
            assert_eq!(marker.is_gradle_settings(), settings);
        }
        assert_eq!(JvmBuildFile::from_name("POM.xml"), None);
        assert_eq!(JvmBuildFile::from_name("build.gradle.kts.bak"), None);
    }
}
