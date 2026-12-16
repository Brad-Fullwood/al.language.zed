#!/usr/bin/env python3
"""Regressions for the planted-defect accuracy benchmark contract."""

from __future__ import annotations

import sys
from unittest.mock import patch
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import accuracy_bench


class ResultInitializationTests(unittest.TestCase):
    def test_prepares_nested_output_directory_before_lsp_logging(self) -> None:
        with tempfile.TemporaryDirectory() as root:
            result = Path(root) / "fresh" / "nested" / "accuracy.json"
            with patch.object(accuracy_bench, "RESULT_PATH", result):
                accuracy_bench.prepare_result_directory()
            self.assertTrue(result.parent.is_dir())

    def test_published_results_replace_checkout_specific_paths(self) -> None:
        repo = str(Path(accuracy_bench.REPO).resolve())
        value = {
            "diagnostics": [
                {
                    "file": f"{repo}/benchmarks/projects/accuracy/case/src/Case.al",
                    "message": f"workspace source '{repo}/benchmarks/projects/accuracy/case/src/Case.al'",
                }
            ]
        }
        sanitized = accuracy_bench.sanitize_published_value(value)
        self.assertNotIn(repo, str(sanitized))
        self.assertIn("<repo>/benchmarks/projects/accuracy", str(sanitized))



class ScoringTests(unittest.TestCase):
    def test_control_changes_validity_and_exit_status(self):
        from contextlib import ExitStack, redirect_stdout, redirect_stderr
        import io
        import json
        import gen_accuracy_corpus as corpus
        from package_staging import PACKAGE_NAMES, stage_package_set

        with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
            root = Path(tmp)
            source = root / "pinned"
            source.mkdir()
            for name in PACKAGE_NAMES:
                (source / name).write_bytes(b"package")
            manifest = []
            for case in (corpus.CASES[0], corpus.CASES[-1]):
                project = root / case["id"]
                stage_package_set(project, source)
                manifest.append(dict(id=case["id"], project=str(project), files=["Case.al"],
                                     expected=case["expected"], expect=case["detects"],
                                     **{"class": case["cls"]}))
            (root / "manifest.json").write_text(json.dumps(manifest))
            result = root / "result.json"
            stack.enter_context(patch.multiple(accuracy_bench, REPO=tmp, ROOT=tmp, RESULT_PATH=result))
            stack.enter_context(redirect_stdout(io.StringIO()))
            stack.enter_context(redirect_stderr(io.StringIO()))
            for name in ("compiler_metadata", "repository_metadata"):
                stack.enter_context(patch.object(accuracy_bench, name, return_value={}))
            stack.enter_context(patch.object(accuracy_bench.subprocess, "run"))
            clean = dict(rc=0, diagnostics=[], timed_out=False, parse_error=None, ms=1)
            for name in ("run_alc", "run_native_check", "run_al_lsp"):
                stack.enter_context(patch.object(accuracy_bench, name, return_value=clean))
            rejected = dict(clean, rc=1, diagnostics=[
                dict(file="Case.al", line=5, code="ALN2401", severity="error", message="Customer")])
            build = stack.enter_context(patch.object(accuracy_bench, "run_native_build",
                                                     side_effect=[clean, rejected, clean, clean]))
            self.assertEqual(accuracy_bench.main(), 1)
            invalid = json.loads(result.read_text())
            self.assertFalse(invalid["valid"])
            self.assertEqual(invalid["failedControls"], ["native_build"])
            self.assertEqual(accuracy_bench.main(), 0)
            self.assertTrue(json.loads(result.read_text())["valid"])
            (project / ".alpackages" / PACKAGE_NAMES[0]).unlink()
            self.assertEqual(accuracy_bench.main(), 2)
            self.assertFalse(json.loads(result.read_text())["valid"])
            self.assertEqual(build.call_count, 4)

    def test_package_layouts(self):
        from package_staging import PACKAGE_NAMES, stage_package_set, package_problems
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "packages"
            project = Path(tmp) / "case"
            source.mkdir()
            project.mkdir()
            for name in PACKAGE_NAMES:
                (source / name).write_bytes(b"fixture")
            (project / ".alpackages").symlink_to(source)
            self.assertEqual(len(package_problems(project)), len(PACKAGE_NAMES))
            stage_package_set(project, source)
            self.assertEqual(package_problems(project), [])
            self.assertFalse((project / ".alpackages").is_symlink())

    def test_unrelated_error_and_warning_only(self):
        site = dict(code="AL0132", file="Case.al", line=7)
        case = {"class": "binding", "expected": {"native_build": [site]}}
        def score(**kwargs):
            d = {**site, "message": "", "severity": "warning", **kwargs}
            return accuracy_bench.judge(case, [d], "native_build", 0)
        self.assertFalse(score(code="ALN2401", line=5)["caught"])
        self.assertFalse(score(code="ALN2401")["caught"])
        self.assertFalse(score(line=5)["caught"])
        self.assertTrue(score()["warning_only"])
        self.assertFalse(score()["rejected"])

    def test_control_fails_on_warning_or_rejection(self):
        case = {"class": "control"}
        warning = dict(code="AL1", line=1, file="Case.al", message="", severity="warning")
        self.assertFalse(accuracy_bench.judge(case, [warning], "alc", 0)["caught"])
        self.assertFalse(accuracy_bench.judge(case, [], "alc", 1)["caught"])

    def test_compiler_progress_excludes_other_work(self):
        def progress(token, kind):
            return {"method": "$/progress", "params": {"token": token, "value": {"kind": kind}}}
        events = [(progress("al-project-analysis-1", "begin"), 1),
                  (progress("other", "end"), 2)]
        self.assertEqual(accuracy_bench.compiler_completion(events), (None, ""))
        events.append((progress("al-project-analysis-1", "end"), 3))
        self.assertEqual(accuracy_bench.compiler_completion(events), (3, ""))

    def test_latest_publication_replaces_earlier_diagnostics(self):
        uri = "file:///Case.al"
        def event(t, items):
            return ({"method": "textDocument/publishDiagnostics",
                     "params": {"uri": uri, "diagnostics": items}}, t)
        first, last = accuracy_bench.publications([
            event(1, [{"code": "old"}]), event(2, []), event(3, [{"code": "new"}])
        ], {uri: "Case.al"}, 0)
        self.assertEqual(first[uri], (1, [{"code": "old"}]))
        self.assertEqual(last[uri], (3, [{"code": "new"}]))


if __name__ == "__main__":
    unittest.main()
