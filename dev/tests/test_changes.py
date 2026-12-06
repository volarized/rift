"""A pull request runs the Rust jobs unless it changes documentation alone."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path

from rift_dev.changes import bun_dependencies_changed, rust_needed


def git(repository: Path, *arguments: str) -> None:
    subprocess.run(
        ["git", "-C", str(repository), *arguments],
        check=True,
        capture_output=True,
    )


class PullRequestChangeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory()
        self.repository = Path(self.directory.name)
        git(self.repository, "init", "-q", "-b", "main")
        git(self.repository, "config", "user.email", "ci@example.invalid")
        git(self.repository, "config", "user.name", "ci")
        git(self.repository, "config", "commit.gpgsign", "false")
        self.write("crates/rift/src/lib.rs", "pub fn served() {}\n")
        self.write("docs/content/index.mdx", "# Rift\n")
        self.write("README.md", "# Rift\n")
        self.commit("base")

    def tearDown(self) -> None:
        self.directory.cleanup()

    def write(self, path: str, text: str) -> None:
        file = self.repository / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(text, encoding="utf-8")

    def commit(self, message: str) -> None:
        git(self.repository, "add", "-A")
        git(self.repository, "commit", "-q", "-m", message)

    def needed(self) -> bool:
        return rust_needed("pull_request", self.repository)

    def audited(self) -> bool:
        return bun_dependencies_changed("pull_request", self.repository)

    def test_documentation_alone_skips_the_rust_jobs(self) -> None:
        self.write("docs/content/index.mdx", "# Rift\n\nMore.\n")
        self.write("README.md", "# Rift\n\nMore.\n")
        self.commit("docs")
        self.assertFalse(self.needed())

    def test_a_rename_out_of_crates_runs_the_rust_jobs(self) -> None:
        git(self.repository, "mv", "crates/rift/src/lib.rs", "docs/lib.rs")
        self.commit("move")
        self.assertTrue(self.needed())

    def test_a_rename_into_a_root_markdown_file_runs_the_rust_jobs(self) -> None:
        git(self.repository, "mv", "crates/rift/src/lib.rs", "NOTES.md")
        self.commit("move")
        self.assertTrue(self.needed())

    def test_an_installer_script_runs_the_rust_jobs(self) -> None:
        for installer in ("docs/public/install.sh", "docs/public/install.ps1"):
            with self.subTest(installer=installer):
                self.write(installer, f"# {installer}\n")
                self.commit(installer)
                self.assertTrue(self.needed())
                git(self.repository, "reset", "-q", "--hard", "HEAD^")

    def test_markdown_inside_a_crate_runs_the_rust_jobs(self) -> None:
        self.write("crates/rift/README.md", "# Crate\n")
        self.commit("crate readme")
        self.assertTrue(self.needed())

    def test_an_unreadable_base_runs_the_rust_jobs(self) -> None:
        orphan = Path(self.directory.name) / "orphan"
        orphan.mkdir()
        git(orphan, "init", "-q", "-b", "main")
        git(orphan, "config", "user.email", "ci@example.invalid")
        git(orphan, "config", "user.name", "ci")
        git(orphan, "config", "commit.gpgsign", "false")
        (orphan / "README.md").write_text("# Only\n", encoding="utf-8")
        git(orphan, "add", "-A")
        git(orphan, "commit", "-q", "-m", "first")
        self.assertTrue(rust_needed("pull_request", orphan))

    def test_a_push_runs_the_rust_jobs(self) -> None:
        self.write("README.md", "# Rift\n\nMore.\n")
        self.commit("docs")
        self.assertTrue(rust_needed("push", self.repository))

    def test_the_audit_runs_only_when_a_dependency_file_changes(self) -> None:
        self.write("docs/content/index.mdx", "# Rift\n\nMore.\n")
        self.commit("docs")
        self.assertFalse(self.audited())
        for path in (
            "docs/package.json",
            "docs/bun.lock",
            "tools/runner/bun.lock",
            "bun.lock",
        ):
            with self.subTest(path=path):
                self.write(path, "{}\n")
                self.commit(path)
                self.assertTrue(self.audited())
                git(self.repository, "reset", "-q", "--hard", "HEAD^")

    def test_an_unreadable_base_runs_the_audit(self) -> None:
        orphan = Path(self.directory.name) / "orphan"
        orphan.mkdir()
        git(orphan, "init", "-q", "-b", "main")
        self.assertTrue(bun_dependencies_changed("pull_request", orphan))

    def test_a_push_runs_the_audit(self) -> None:
        self.assertTrue(bun_dependencies_changed("push", self.repository))


if __name__ == "__main__":
    unittest.main()
