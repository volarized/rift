//! Maven and Gradle project files.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use rift_protocol::dependencies::DependenciesCollectionConfiguration;
use rift_protocol::read::ProjectPath;

use crate::reading::{InputReading, InputReadings};
use crate::resolver::StaticInputs;
use crate::stdlib::{LanguageVersion, LanguageVersionKind, file_text};

// Tests count visited nodes, tokens, and scanned or copied bytes.
macro_rules! count_work {
    ($amount:expr) => {
        #[cfg(test)]
        tests::WORK.with(|work| work.set(work.get() + $amount));
    };
}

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

/// Most bytes one version file is read within, by the bound of its kind.
pub(crate) fn version_file_bytes_max(
    file: &str,
    collection: DependenciesCollectionConfiguration,
) -> u64 {
    if JvmBuildFile::from_name(file).is_some() {
        collection.project_size.bytes()
    } else {
        collection.pin_size.bytes()
    }
}

/// Reads declarations as text. No Gradle, Maven, or JVM process runs. `readings` takes what
/// each file states on its own.
pub(crate) fn declared_versions(
    root: &Path,
    inputs: &mut dyn StaticInputs,
    watched: &mut Vec<ProjectPath>,
    readings: &mut InputReadings,
) -> JvmVersions {
    let files: Vec<_> = VERSION_FILES
        .into_iter()
        .map(|file| {
            let path = ProjectPath(file.to_owned());
            let maximum = version_file_bytes_max(file, inputs.collection());
            let text = file_text(inputs, &root.join(file), maximum).unwrap_or_default();
            let reading = InputReading::version_file(file, &text);
            readings.insert(path.clone(), Arc::new(reading));
            watched.push(path);
            (file, text)
        })
        .collect();
    versions_from_text(&files)
}

fn versions_from_text(files: &[(&str, String)]) -> JvmVersions {
    let mut declarations = JvmDeclarations::default();
    for (file, text) in files {
        declarations.read(file, text);
    }
    let java = first(declarations.java);
    JvmVersions {
        kotlin_jdk: first(declarations.kotlin_jdk).or_else(|| java.clone()),
        java,
        kotlin: first(declarations.kotlin),
    }
}

type Declarations = Vec<(u8, LanguageVersion)>;

/// Every Java and Kotlin version declaration read, each with the rank of its source.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct JvmDeclarations {
    java: Declarations,
    kotlin: Declarations,
    kotlin_jdk: Declarations,
}

impl JvmDeclarations {
    /// The declarations `text`, the content of the version file `file`, states on its own.
    pub(crate) fn of(file: &str, text: &str) -> Self {
        let mut declarations = Self::default();
        declarations.read(file, text);
        declarations
    }

    /// Adds the declarations of one version file; one ranked behind a declaration already
    /// held is left out.
    fn read(&mut self, file: &str, text: &str) {
        let Self {
            java,
            kotlin,
            kotlin_jdk,
        } = self;
        if JvmBuildFile::from_name(file).is_some_and(|file| file.system() == JvmBuildSystem::Gradle)
        {
            gradle_versions(file, text, java, kotlin, kotlin_jdk);
        } else if file == "pom.xml" {
            maven_versions(file, text, java, kotlin, kotlin_jdk);
        } else if file == ".java-version" {
            if let Some(value) = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && !line.starts_with('#'))
            {
                let value = value.split('#').next().unwrap_or_default().trim();
                collect(java, 7, version_kind(value), value, file);
            }
        } else if file == ".sdkmanrc" {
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
                    collect(java, 8, version_kind(value), value, file);
                }
            }
        }
    }
}

fn gradle_versions(
    file: &str,
    text: &str,
    java: &mut Declarations,
    kotlin: &mut Declarations,
    kotlin_jdk: &mut Declarations,
) {
    let tokens = gradle_tokens(text);
    gradle_values(&tokens, |path, value| {
        let rank = if path.ends_with("options.release") {
            Some((0, LanguageVersionKind::Version))
        } else if path.ends_with("toolchain.languageVersion")
            || path.ends_with("jvmToolchain")
            || path.ends_with("jvmToolchain.languageVersion")
        {
            Some((2, version_kind(value)))
        } else if path.ends_with("sourceCompatibility") {
            Some((5, LanguageVersionKind::Minimum))
        } else {
            None
        };
        if let Some((rank, kind)) = rank {
            collect(java, rank, kind, value, file);
        }
        if path.ends_with("jvmToolchain") || path.ends_with("jvmToolchain.languageVersion") {
            collect(kotlin_jdk, 2, version_kind(value), value, file);
        }
    });
    for (index, &token) in tokens.iter().enumerate() {
        count_work!(1);
        if let Some(value) = literal(token).and_then(|word| word.strip_prefix("-Xjdk-release=")) {
            collect(kotlin_jdk, 0, LanguageVersionKind::Version, value, file);
        }
        if let Some(value) =
            literal(token).and_then(|word| word.strip_prefix("org.jetbrains.kotlin:kotlin-stdlib:"))
        {
            collect(kotlin, 0, version_kind(value), value, file);
        }
        if token == "kotlin" && tokens.get(index + 1).is_some_and(|t| *t == "(") {
            let name = tokens.get(index + 2).and_then(|t| literal(t));
            if name.is_some_and(|name| name.starts_with("stdlib")) {
                let version = tokens
                    .get(index + 3)
                    .filter(|token| **token == ",")
                    .and_then(|_| {
                        let next = if tokens
                            .get(index + 4)
                            .is_some_and(|token| *token == "version")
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
            && tokens.get(index + 1).is_some_and(|t| *t == "(")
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
    let index = XmlIndex::new(&nodes);
    for (position, node) in nodes.iter().enumerate() {
        count_work!(1);
        let Some((value, kind)) = index.version(position) else {
            continue;
        };
        let rank = match node.name.as_str() {
            "maven.compiler.release" if project_property(&nodes, position) => {
                Some((1, LanguageVersionKind::Version))
            }
            "maven.compiler.source" if project_property(&nodes, position) => {
                Some((6, LanguageVersionKind::Minimum))
            }
            "release" if index.in_plugin(position, "maven-compiler-plugin") => {
                Some((0, LanguageVersionKind::Version))
            }
            "source" if index.in_plugin(position, "maven-compiler-plugin") => {
                Some((5, LanguageVersionKind::Minimum))
            }
            "version"
                if parent_is(&nodes, position, "jdkToolchain")
                    && index.in_plugin(position, "maven-compiler-plugin") =>
            {
                Some((3, kind))
            }
            "version"
                if parent_is(&nodes, position, "jdk")
                    && index.in_plugin(position, "maven-toolchains-plugin") =>
            {
                Some((4, kind))
            }
            _ => None,
        };
        if let Some((rank, kind)) = rank {
            collect(java, rank, kind, value, file);
        }
        if node.name == "jdkRelease" && index.in_plugin(position, "kotlin-maven-plugin") {
            collect(kotlin_jdk, 0, LanguageVersionKind::Version, value, file);
        } else if node.name == "kotlin.compiler.jdkRelease" && project_property(&nodes, position) {
            collect(kotlin_jdk, 1, LanguageVersionKind::Version, value, file);
        }
        if node.name == "version" {
            if index.has_artifact(position, "kotlin-stdlib") && index.has_kotlin_group(position) {
                collect(kotlin, 0, kind, value, file);
            } else if index.has_artifact(position, "kotlin-maven-plugin")
                && index.has_kotlin_group(position)
            {
                collect(kotlin, 1, kind, value, file);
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
    if values.iter().any(|(previous, _)| *previous <= rank) {
        return;
    }
    let value = value.trim();
    if !valid_version(value) {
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

fn numeric_version(value: &str) -> bool {
    count_work!(value.len());
    value
        .split('.')
        .all(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

fn valid_version(value: &str) -> bool {
    if numeric_version(value) {
        return true;
    }
    count_work!(value.len());
    if let Some((core, suffix)) = value.split_once(['-', '_']) {
        count_work!(suffix.len());
        return numeric_version(core)
            && suffix
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    }
    if let Some(prefix) = value.strip_suffix('+') {
        return numeric_version(prefix.strip_suffix('.').unwrap_or(prefix));
    }
    if let Some(prefix) = value.strip_suffix('*') {
        return prefix.is_empty() || prefix.strip_suffix('.').is_some_and(numeric_version);
    }
    let Some(range) = value
        .strip_prefix(['[', '('])
        .and_then(|v| v.strip_suffix([']', ')']))
    else {
        return false;
    };
    if let Some((lower, upper)) = range.split_once(',') {
        (!lower.trim().is_empty() || !upper.trim().is_empty())
            && [lower.trim(), upper.trim()]
                .into_iter()
                .all(|bound| bound.is_empty() || numeric_version(bound))
    } else {
        value.starts_with('[') && value.ends_with(']') && numeric_version(range.trim())
    }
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
    token.strip_prefix(['\'', '"'])
}

fn following_version<'a>(tokens: &[&'a str], start: usize) -> Option<&'a str> {
    let mut index = start;
    if *tokens.get(index)? == ")" {
        index += 1;
    }
    if *tokens.get(index)? != "version" {
        return None;
    }
    index += 1;
    if *tokens.get(index)? == "(" {
        index += 1;
    }
    literal(tokens.get(index)?)
}

fn gradle_tokens(text: &str) -> Vec<&str> {
    let mut chars = text.char_indices().peekable();
    let mut tokens = Vec::new();
    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            count_work!(ch.len_utf8());
            continue;
        }
        if ch == '/' && chars.peek().is_some_and(|(_, ch)| *ch == '/') {
            for (_, ch) in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
        } else if ch == '/' && chars.peek().is_some_and(|(_, ch)| *ch == '*') {
            chars.next();
            while let Some((_, ch)) = chars.next() {
                if ch == '*' && chars.peek().is_some_and(|(_, ch)| *ch == '/') {
                    chars.next();
                    break;
                }
            }
        } else if ch == '\'' || ch == '"' {
            let mut end = text.len();
            while let Some((position, next)) = chars.next() {
                if next == ch {
                    end = position;
                    break;
                }
                if next == '\\' {
                    chars.next();
                }
            }
            tokens.push(&text[start..end]);
        } else if ch.is_alphanumeric() || ch == '_' {
            while chars
                .peek()
                .is_some_and(|(_, ch)| ch.is_alphanumeric() || matches!(ch, '_' | '.'))
            {
                chars.next();
            }
            let end = chars.peek().map_or(text.len(), |(position, _)| *position);
            tokens.push(&text[start..end]);
        } else {
            tokens.push(&text[start..start + ch.len_utf8()]);
        }
        count_work!(chars.peek().map_or(text.len(), |(position, _)| *position) - start);
    }
    tokens
}

fn gradle_values(tokens: &[&str], mut visit: impl FnMut(&str, &str)) {
    let mut scopes = Vec::new();
    let mut path = String::new();
    for (index, &token) in tokens.iter().enumerate() {
        count_work!(1);
        if token == "{" {
            scopes.push(path.len());
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(index.checked_sub(1).map_or("", |previous| tokens[previous]));
            count_work!(
                index
                    .checked_sub(1)
                    .map_or(0, |previous| tokens[previous].len())
                    + 1
            );
        } else if token == "}" {
            if let Some(length) = scopes.pop() {
                path.truncate(length);
            }
        } else if literal(token).is_none() && token.chars().next().is_some_and(char::is_alphabetic)
        {
            let key = token.strip_suffix(".set").unwrap_or(token);
            let mut next = index + 1;
            if tokens.get(next).is_some_and(|t| *t == "=" || *t == "(") {
                next += 1;
            }
            let Some(&token) = tokens.get(next) else {
                continue;
            };
            let length = path.len();
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(key);
            count_work!(key.len() + 1);
            if token == "JavaLanguageVersion.of" || token == "JavaVersion.toVersion" {
                if tokens.get(next + 1) == Some(&"(")
                    && let Some(&argument) = tokens.get(next + 2)
                    && tokens.get(next + 3) == Some(&")")
                    && let Some(value) =
                        literal(argument).or_else(|| numeric_version(argument).then_some(argument))
                {
                    visit(&path, value);
                }
            } else if let Some(value) = token.strip_prefix("JavaVersion.VERSION_") {
                count_work!(value.len());
                visit(&path, &value.replace('_', "."));
            } else if let Some(value) =
                literal(token).or_else(|| numeric_version(token).then_some(token))
            {
                visit(&path, value);
            }
            path.truncate(length);
        }
    }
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
        count_work!(before.len() + 1);
        if let Some(&index) = stack.last() {
            nodes[index].text.push_str(before);
        }
        if let Some(comment) = after.strip_prefix("!--") {
            let Some((_, rest)) = comment.split_once("-->") else {
                break;
            };
            count_work!(after.len() - rest.len());
            text = rest;
            continue;
        }
        let Some((tag, rest)) = after.split_once('>') else {
            break;
        };
        count_work!(tag.len() + 1);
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

struct XmlIndex<'a> {
    nodes: &'a [XmlNode],
    siblings: Vec<u8>,
    plugins: Vec<Option<usize>>,
    values: Vec<&'a str>,
    references: Vec<Option<usize>>,
    kinds: Vec<Option<LanguageVersionKind>>,
}

fn artifact_flag(value: &str) -> u8 {
    match value {
        "maven-compiler-plugin" => 1,
        "maven-toolchains-plugin" => 2,
        "kotlin-maven-plugin" => 4,
        "kotlin-stdlib" => 8,
        _ => 0,
    }
}

impl<'a> XmlIndex<'a> {
    fn new(nodes: &'a [XmlNode]) -> Self {
        let mut siblings = vec![0; nodes.len()];
        let mut plugins = vec![None; nodes.len()];
        let mut properties = HashMap::new();
        let values: Vec<_> = nodes.iter().map(|node| node.text.trim()).collect();
        for (index, node) in nodes.iter().enumerate() {
            count_work!(1);
            if let Some(parent) = node.parent {
                match node.name.as_str() {
                    "artifactId" => siblings[parent] |= artifact_flag(values[index]),
                    "groupId" if values[index] == "org.jetbrains.kotlin" => siblings[parent] |= 16,
                    _ => {}
                }
                plugins[index] = if nodes[parent].name == "plugin" {
                    Some(parent)
                } else {
                    plugins[parent]
                };
            }
            if project_property(nodes, index) {
                properties.entry(node.name.as_str()).or_insert(index);
            }
        }
        let references = values
            .iter()
            .map(|value| {
                count_work!(value.len() + 1);
                value
                    .strip_prefix("${")
                    .and_then(|v| v.strip_suffix('}'))
                    .and_then(|name| properties.get(name).copied())
            })
            .collect();
        let kinds = values
            .iter()
            .map(|value| valid_version(value).then(|| version_kind(value)))
            .collect();
        Self {
            nodes,
            siblings,
            plugins,
            values,
            references,
            kinds,
        }
    }

    fn has_kotlin_group(&self, index: usize) -> bool {
        count_work!(1);
        self.nodes[index]
            .parent
            .is_some_and(|parent| self.siblings[parent] & 16 != 0)
    }

    fn has_artifact(&self, index: usize, artifact: &str) -> bool {
        count_work!(1);
        self.nodes[index]
            .parent
            .is_some_and(|parent| self.siblings[parent] & artifact_flag(artifact) != 0)
    }

    fn in_plugin(&self, index: usize, artifact: &str) -> bool {
        count_work!(1);
        self.plugins[index]
            .is_some_and(|plugin| self.siblings[plugin] & artifact_flag(artifact) != 0)
    }

    fn version(&self, mut index: usize) -> Option<(&'a str, LanguageVersionKind)> {
        for _ in 0..8 {
            count_work!(1);
            let Some(reference) = self.references[index] else {
                break;
            };
            index = reference;
        }
        Some((self.values[index], self.kinds[index]?))
    }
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

    std::thread_local! {
        pub(super) static WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    const ROOT: &str = "/work/example-project";

    fn bounded_versions(file: &str, text: String) -> JvmVersions {
        let maximum = text.len() * 8;
        WORK.with(|work| work.set(0));
        let versions = versions_from_text(&[(file, text)]);
        let work = WORK.with(std::cell::Cell::get);
        assert!(work > 0 && work <= maximum, "{file}: {work} > {maximum}");
        versions
    }

    fn read(files: &[(&str, &str)]) -> JvmVersions {
        let mut inputs = RecordedInspector::default();
        for (file, text) in files {
            inputs = inputs.with_file(format!("{ROOT}/{file}"), *text);
        }
        let mut watched = Vec::new();
        let versions = declared_versions(
            Path::new(ROOT),
            &mut inputs,
            &mut watched,
            &mut InputReadings::new(),
        );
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
    fn java_version_file_keeps_early_access() {
        assert_eq!(
            read(&[(".java-version", "23-ea"), (".sdkmanrc", "java=21-tem")]).java,
            Some(declared(
                "23-ea",
                ".java-version",
                LanguageVersionKind::Version
            ))
        );
    }

    #[test]
    fn java_version_file_keeps_update() {
        assert_eq!(
            read(&[(".java-version", "1.8.0_292"), (".sdkmanrc", "java=21-tem")]).java,
            Some(declared(
                "1.8.0_292",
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
    fn kotlin_stdlib_keeps_beta_version() {
        for (file, text) in [
            (
                "build.gradle.kts",
                "plugins { kotlin(\"jvm\") version \"2.1.0\" }; dependencies { implementation(\"org.jetbrains.kotlin:kotlin-stdlib:2.0.0-Beta1\") }",
            ),
            (
                "pom.xml",
                "<project><dependencies><dependency><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-stdlib</artifactId><version>2.0.0-Beta1</version></dependency></dependencies></project>",
            ),
        ] {
            assert_eq!(
                read(&[(file, text)]).kotlin,
                Some(declared("2.0.0-Beta1", file, LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn kotlin_plugin_keeps_pre_release() {
        for (file, text) in [
            (
                "build.gradle.kts",
                "plugins { kotlin(\"jvm\") version \"2.1.0-RC2\" }",
            ),
            (
                "pom.xml",
                "<project><build><plugins><plugin><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-maven-plugin</artifactId><version>2.1.0-RC2</version></plugin></plugins></build></project>",
            ),
        ] {
            assert_eq!(
                read(&[(file, text)]).kotlin,
                Some(declared("2.1.0-RC2", file, LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn kotlin_maven_versions_require_matching_group_and_artifact_siblings() {
        for (group, artifact) in [
            ("org.jetbrains.kotlin", "other-library"),
            ("other.group", "kotlin-stdlib"),
            ("other.group", "kotlin-maven-plugin"),
        ] {
            let pom = format!(
                "<project><dependencies><dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId><version>2.0.21</version></dependency></dependencies><build><plugins><plugin><groupId>org.jetbrains.kotlin</groupId><artifactId>kotlin-maven-plugin</artifactId><version>2.1.0</version></plugin></plugins></build></project>"
            );
            assert_eq!(
                read(&[("pom.xml", &pom)]).kotlin,
                Some(declared("2.1.0", "pom.xml", LanguageVersionKind::Version))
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
    fn digit_bearing_identifiers_fall_through_to_pin() {
        for argument in ["libs.versions.jdk17.get()", "JAVA_17", "java17Version"] {
            for call in ["JavaLanguageVersion.of", "JavaVersion.toVersion"] {
                let text =
                    format!("java {{ toolchain {{ languageVersion.set({call}({argument})) }} }}");
                assert_eq!(
                    read(&[("build.gradle.kts", &text), (".java-version", "21")]).java,
                    Some(declared(
                        "21",
                        ".java-version",
                        LanguageVersionKind::Version
                    ))
                );
            }
        }
        for value in [
            "jdk17",
            "17..0",
            "17foo",
            "[jdk17,23)",
            "17..+",
            "jdk17-ea",
            "JAVA_17",
            "17foo-RC2",
            "17..0-ea",
            "17-",
            "17_",
            "17--",
            "17-.",
            "17_-",
            "2.1.0-_",
            "17-ea${build}",
        ] {
            let pom = pom_plugin(
                "maven-compiler-plugin",
                &format!("<release>{value}</release>"),
            );
            assert_eq!(
                read(&[("pom.xml", &pom), (".java-version", "21")]).java,
                Some(declared(
                    "21",
                    ".java-version",
                    LanguageVersionKind::Version
                ))
            );
        }
    }

    #[test]
    fn jvm_files_use_project_and_pin_bounds() {
        use crate::fixture::RecordedInspector;
        use rift_protocol::dependencies::DependenciesCollectionConfiguration;
        let collection = DependenciesCollectionConfiguration::default();
        for file in VERSION_FILES {
            let maximum = if JvmBuildFile::from_name(file).is_some() {
                collection.project_size.bytes()
            } else {
                collection.pin_size.bytes()
            };
            let declaration = match file {
                "pom.xml" => pom_plugin("maven-compiler-plugin", "<release>17</release>"),
                ".java-version" => "17".to_owned(),
                ".sdkmanrc" => "java=17-tem".to_owned(),
                _ => "options.release = 17".to_owned(),
            };
            let padded = format!(
                "{declaration}{}",
                " ".repeat(usize::try_from(maximum).expect("collection bound fits usize") + 1)
            );
            let mut inputs =
                RecordedInspector::default().with_file(format!("{ROOT}/{file}"), padded);
            let fallback = if file == ".java-version" {
                ".sdkmanrc"
            } else {
                ".java-version"
            };
            inputs = inputs.with_file(
                format!("{ROOT}/{fallback}"),
                if fallback == ".sdkmanrc" {
                    "java=21-tem"
                } else {
                    "21"
                },
            );
            assert_eq!(
                declared_versions(
                    Path::new(ROOT),
                    &mut inputs,
                    &mut Vec::new(),
                    &mut InputReadings::new(),
                )
                .java,
                Some(declared("21", fallback, LanguageVersionKind::Version)),
                "{file}"
            );
        }
    }

    #[test]
    fn large_adversarial_pom_finishes_with_the_declared_version() {
        let count = 40_000;
        let pom = format!(
            "<project><dependencies><dependency>{}</dependency></dependencies><properties><maven.compiler.release>21</maven.compiler.release></properties></project>",
            "<version/>".repeat(count)
        );
        let nested = format!(
            "<project><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>{}{}{}</plugin></plugins></build></project>",
            "<configuration>".repeat(count),
            "<release>21</release>".repeat(count),
            "</configuration>".repeat(count)
        );
        let properties = format!(
            "<project><properties>{}<jdk>21</jdk></properties><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration>{}</configuration></plugin></plugins></build></project>",
            "<unused/>".repeat(count),
            "<release>${jdk}</release>".repeat(count)
        );
        for text in [pom, nested, properties] {
            let versions = bounded_versions("pom.xml", text);
            assert_eq!(
                versions.java,
                Some(declared("21", "pom.xml", LanguageVersionKind::Version))
            );
        }
    }

    #[test]
    fn repeated_maven_property_values_finish_with_the_declared_version() {
        let value = format!("{}1", "1.".repeat(40_000));
        let pom = format!(
            "<project><properties><jdk>{value}</jdk></properties><build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId><configuration>{}</configuration></plugin></plugins></build></project>",
            "<release>${jdk}</release>".repeat(40_000)
        );
        let versions = bounded_versions("pom.xml", pom);
        assert_eq!(
            versions.java,
            Some(declared(&value, "pom.xml", LanguageVersionKind::Version))
        );
    }

    #[test]
    fn nested_gradle_work_is_bounded() {
        let count = 256;
        let gradle = format!(
            "{}{}{}; options.release = 21",
            "a{".repeat(count),
            "b=1;".repeat(count),
            "}".repeat(count),
        );
        let versions = bounded_versions("build.gradle", gradle);
        assert_eq!(
            versions.java,
            Some(declared("21", "build.gradle", LanguageVersionKind::Version))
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
