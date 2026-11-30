"""Offline regressions for the dependency audit/editor."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("update_deps", Path(__file__).with_name("update-deps.py"))
updater = importlib.util.module_from_spec(spec)
spec.loader.exec_module(updater)


class UpdateTests(unittest.TestCase):
    def run_audit(self, manifest, latest="1.2.4", args=("--json",), resolver="[dependencies]\n"):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            path = root / "Cargo.toml"
            path.write_text(manifest)
            pure = root / "crates/fsw-path/Cargo.toml"
            pure.parent.mkdir(parents=True)
            pure.write_text(resolver)
            output = io.StringIO()
            errors = io.StringIO()
            with patch.object(updater, "ROOT", root), patch.object(updater, "collect_manifests", return_value=[path]), \
                 patch.object(updater, "get_latest_version", return_value=(latest, False)), \
                 patch("sys.argv", ["update-deps", *args]), patch("builtins.input", return_value="y"), \
                 contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
                code = updater.main()
            return code, output.getvalue(), errors.getvalue(), path.read_text()

    def test_failed_lookup_is_not_success(self):
        code, output, err, _ = self.run_audit('[dependencies]\nfoo = "1.2.3"\n', latest=None)
        self.assertEqual(code, 1)
        self.assertEqual(json.loads(output)[0]["status"], "lookup failed")
        self.assertNotIn("are up to date", err)

    def test_json_never_edits(self):
        content = '[dependencies]\nfoo = "1.2.3"\n'
        self.assertEqual(self.run_audit(content)[3], content)

    def test_repeated_target_build_and_dev_declarations_all_update(self):
        content = '[dependencies]\nfoo = "1.2.3"\n[target.x.build-dependencies]\nfoo = {version = "1.2.3"}\n[target.y.dev-dependencies]\nfoo = "1.2.3"\n'
        code, _, _, after = self.run_audit(content, args=())
        self.assertEqual(code, 0)
        self.assertEqual(after.count("1.2.4"), 3)

    def test_zero_major_breaking_update_requires_manual_migration(self):
        content = '[dependencies]\nfoo = "0.2.3"\n'
        _, output, _, after = self.run_audit(content, latest="0.3.0", args=())
        self.assertIn("MAJOR", output)
        self.assertEqual(content, after)

    def test_local_and_git_dependencies_not_edited(self):
        content = '[dependencies]\nfoo = { path = "../foo", version = "1.2.3" }\nbar = {git = "https://example.invalid/repo", version = "1.2.3"}\n'
        self.assertEqual(self.run_audit(content, args=())[3], content)

    def test_named_table_and_alias_reported(self):
        content = '[dependencies]\nlocal = { package = "foo", version = "1.2.3" }\n[dependencies.bar]\nversion = "1.2.3"\n'
        rows = json.loads(self.run_audit(content)[1])
        self.assertEqual(len(rows), 2)
        self.assertTrue(all("manual review" in row["status"] for row in rows))

    def test_zero_dependency_gate_runs_before_writes(self):
        content = '[dependencies]\nfoo = "1.2.3"\n'
        code, _, _, after = self.run_audit(content, args=(), resolver='[target.x.dev-dependencies]\nfoo = "1"\n')
        self.assertEqual(code, 1)
        self.assertEqual(after, content)

    def test_differing_requirements_never_overwritten(self):
        content = '[dependencies]\nfoo = "1.2.3"\n[target.x.dependencies]\nfoo = "2.0.0"\n'
        self.assertEqual(self.run_audit(content, args=())[3], content)

    def test_indented_declaration_updates(self):
        content = '[dependencies]\n  foo = "1.2.3"\n'
        self.assertIn('foo = "1.2.4"', self.run_audit(content, args=())[3])

    def test_older_registry_result_never_downgrades(self):
        content = '[dependencies]\nfoo = "1.2.5"\n'
        self.assertEqual(self.run_audit(content, args=())[3], content)


if __name__ == "__main__":
    unittest.main()
