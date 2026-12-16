"""Run compiler and selected-build resolution proofs with admitted toolchains."""

from __future__ import annotations

import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

SOURCES = Path(__file__).resolve().parent


def run(arguments: list[str], *, environment: dict[str, str] | None = None) -> None:
    subprocess.run(arguments, check=True, timeout=300, env=environment)


def gradle_inputs(environment: dict[str, str]) -> None:
    with tempfile.TemporaryDirectory(prefix="rift-gradle-proof-") as temporary:
        root = Path(temporary).resolve()
        (root / "config").mkdir()
        (root / "catalogs").mkdir()
        settings = root / "settings.gradle"
        settings.write_text(
            "rootProject.name = 'fixture'\ndependencyResolutionManagement { versionCatalogs { selected { from(files('catalogs/chosen.toml')) } } }\n"
        )
        (root / "build.gradle").write_text(
            "plugins { id 'java' }\napply from: 'config/selected.gradle'\n"
        )
        applied = root / "config/selected.gradle"
        applied.write_text("ext.selectedValue = 1\n")
        catalog = root / "catalogs/chosen.toml"
        catalog.write_text('[versions]\nselected = "1.0"\n')
        source = root / "entry.py"
        source.write_text("f()")
        wrapper = root / "gradlew"
        gradle = Path(environment["GRADLE_HOME"]) / "bin/gradle"
        wrapper.write_text(
            f"#!/bin/sh\necho export >> {shlex.quote(str(root / 'exports'))}\n"
            f'exec sh {shlex.quote(str(gradle))} "$@"\n'
        )
        wrapper.chmod(0o700)
        manifest = root / "sources.json"
        manifest.write_text(
            json.dumps(
                {
                    "producer": "fixture.calls",
                    "revision": 1,
                    "context": {"build": "fixture"},
                    "category": "calls",
                    "sources": [
                        {
                            "unit": "rift://source?namespace=local&path=entry.py",
                            "path": "entry.py",
                            "filename": "entry.py",
                        }
                    ],
                }
            )
        )
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"coverage": "complete", "observations": []},
            }
        )
        host = "import sys; b=sys.argv[1].encode(); sys.stdout.buffer.write(('Content-Length: %d\\r\\n\\r\\n'%len(b)).encode()+b); sys.stdout.flush(); sys.stdin.buffer.read()"
        command = [
            environment["RIFT_COLLECT"],
            "collect",
            str(manifest),
            str(root / "cache.sqlite"),
            "--gradle-root",
            str(root),
            "--",
            sys.executable,
            "-c",
            host,
            body,
        ]

        def collect() -> dict:
            result = subprocess.run(
                command,
                env=environment,
                check=False,
                timeout=300,
                capture_output=True,
                text=True,
            )
            assert result.returncode == 0, result.stderr
            return json.loads(result.stdout)

        first = collect()
        retained = root / "cache.sqlite.gradle.json"
        inputs = set(json.loads(retained.read_text())["inputs"])
        assert {str(settings), str(applied), str(catalog)} <= inputs, inputs
        assert collect()["context"] == first["context"]
        source.write_text("g()")
        assert collect()["context"] == first["context"]
        assert (root / "exports").read_text().splitlines() == ["export"]
        previous = first["context"]
        for path in [applied, catalog, settings]:
            path.write_text(path.read_text() + "\n")
            current = collect()["context"]
            assert current != previous, path
            previous = current
        assert len((root / "exports").read_text().splitlines()) == 4
        print(
            "Gradle reported settings, applied script and custom catalog; source edits reused export"
        )


def main() -> None:
    java = Path(os.environ["JAVA_HOME"]) / "bin"
    kotlin = Path(os.environ["KOTLIN_HOME"])
    gson = Path(os.environ["GSON_JAR"])
    environment = dict(os.environ)
    environment.setdefault("RIFT_WEB_ENGINES", str(SOURCES / "package.json"))
    if "RIFT_COLLECT" not in environment:
        run(["cargo", "build", "--locked", "-p", "rift-collect"])
        target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
        environment["RIFT_COLLECT"] = str((target / "debug" / "rift-collect").resolve())
    gradle_inputs(environment)
    run(["node", "--test", str(SOURCES / "web.test.mjs")], environment=environment)
    with tempfile.TemporaryDirectory(prefix="rift-compiler-proofs-") as temporary:
        classes = Path(temporary)
        sources = SOURCES / "jvm"
        classpath = os.pathsep.join(
            [str(classes), str(gson), str(kotlin / "lib" / "*")]
        )
        run(
            [
                str(java / "javac"),
                "-proc:none",
                "-cp",
                str(gson),
                "-d",
                str(classes),
                *map(str, sorted(sources.glob("*.java"))),
            ]
        )
        restricted = [
            str(java / "java"),
            "--limit-modules=java.se,jdk.compiler,jdk.zipfs,jdk.management,jdk.jartool",
            "--sun-misc-unsafe-memory-access=deny",
            "-Xmx768m",
        ]
        run(
            [
                *restricted,
                "-cp",
                str(kotlin / "lib" / "*"),
                "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler",
                "-kotlin-home",
                str(kotlin),
                "-Xuse-fast-jar-file-system=false",
                "-Xdisable-default-scripting-plugin",
                "-classpath",
                os.pathsep.join(
                    [str(kotlin / "lib" / "kotlin-compiler.jar"), str(classes)]
                ),
                "-d",
                str(classes),
                str(sources / "KotlinFacts.kt"),
            ]
        )
        shutil.copytree(sources / "META-INF", classes / "META-INF", dirs_exist_ok=True)
        run(
            [
                str(java / "javac"),
                "-proc:none",
                "-cp",
                classpath,
                "-d",
                str(classes),
                *map(str, sorted((sources / "tests").glob("*.java"))),
            ]
        )
        run(
            [*restricted, "-cp", classpath, "JvmResolutionTest"],
            environment=environment,
        )
        run(
            [*restricted, "-cp", classpath, "KotlinResolutionTest", str(kotlin)],
            environment=environment,
        )


if __name__ == "__main__":
    main()
