"""Isolated positive and regression fixtures for the engineering quality checks."""

from pathlib import Path
from runpy import run_path
from tempfile import TemporaryDirectory
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = ROOT / "scripts/quality"
workspace = run_path(str(SCRIPTS / "check-workspace.py"))
ci = run_path(str(SCRIPTS / "check-ci-results.py"))


class WorkspaceTests(unittest.TestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        (self.root / "Cargo.toml").write_text("[workspace.lints.rust]\nunsafe_code = 'deny'\n")
        self.manifests = [
            Path("services/writer/Cargo.toml"), Path("services/reader/Cargo.toml"),
            Path("crates/common/Cargo.toml"),
        ]
        for path in self.manifests:
            (self.root / path).parent.mkdir(parents=True)
            (self.root / path).write_text("[lints]\nworkspace = true\n")
        self.metadata = {
            "workspace_root": str(self.root),
            "workspace_members": ["writer", "reader", "common"],
            "packages": [
                {"id": slug, "manifest_path": str(self.root / path), "dependencies": []}
                for slug, path in zip(("writer", "reader", "common"), self.manifests)
            ],
        }

    def test_missing_lints_and_orphan_are_rejected(self):
        self.assertEqual(workspace["check"](self.metadata, self.manifests), [])
        (self.root / self.manifests[0]).write_text("[lints.rust]\nunsafe_code = 'allow'\n")
        errors = workspace["check"](self.metadata, [*self.manifests, Path("services/orphan/Cargo.toml")])
        self.assertIn("add [lints] with workspace = true", errors[0])
        self.assertIn("include this first-party crate", errors[1])

    def test_services_and_shared_crates_cannot_import_foreign_owners(self):
        dependency = {"name": "reader", "rename": "renamed", "path": str(self.root / self.manifests[1].parent)}
        self.metadata["packages"][0]["dependencies"].append(dependency)
        self.metadata["packages"][2]["dependencies"].append(dependency)
        self.metadata["packages"][0]["dependencies"].append({"name": "async-nats", "path": None})
        errors = workspace["check"](self.metadata, self.manifests)
        self.assertEqual(len(errors), 3)
        self.assertEqual(sum("service-owned package reader" in issue for issue in errors), 2)
        self.assertTrue(any("direct async-nats" in issue for issue in errors))

    def test_published_service_clients_can_be_imported(self):
        client = Path("services/reader/client/Cargo.toml")
        (self.root / client).parent.mkdir(parents=True)
        (self.root / client).write_text("[lints]\nworkspace = true\n")
        self.manifests.append(client)
        self.metadata["workspace_members"].append("reader-client")
        self.metadata["packages"].append(
            {"id": "reader-client", "manifest_path": str(self.root / client), "dependencies": []}
        )
        dependency = {"name": "reader-client", "path": str(self.root / client.parent)}
        self.metadata["packages"][0]["dependencies"].append(dependency)
        self.metadata["packages"][2]["dependencies"].append(dependency)
        self.assertEqual(workspace["check"](self.metadata, self.manifests), [])


class CiResultTests(unittest.TestCase):
    def setUp(self):
        self.results = {name: {"result": "success", "outputs": {"attempt": "2"}} for name in (
            "impact", "rust", "infra", "compose", "compose-images", "audit", "contracts",
            "coverage", "service-images", "registry-image", *ci["COMPOSE_LANES"],
        )}
        self.results["impact"]["outputs"]["article_baseline"] = "false"

    def check(self, event="pull_request"):
        return ci["check"](event, self.results, "2")

    def skip_full_jobs(self):
        for job in ("compose-images", *ci["COMPOSE_LANES"], "coverage", "service-images", "registry-image"):
            self.results[job]["result"] = "skipped"

    def test_fast_runs_keep_required_contexts_and_require_expected_skips(self):
        self.skip_full_jobs()
        self.assertEqual(self.check(), [])
        self.assertEqual(ci["check_compose"]("pull_request", self.results, "2"), [])
        for event in ("push", "merge_group"):
            self.results["impact"]["result"] = "skipped"
            self.assertEqual(self.check(event), [])
        self.results["impact"]["result"] = "success"
        for job in ("rust", "audit", "contracts", "compose", "infra", "impact"):
            for state in ("cancelled", "failure", "skipped"):
                with self.subTest(job=job, state=state):
                    self.results[job]["result"] = state
                    self.assertIn(f"{job}: expected success, got {state}", self.check())
            self.results[job]["result"] = "success"
        for job in ("compose-images", *ci["COMPOSE_LANES"], "coverage", "service-images", "registry-image"):
            for state in ("cancelled", "failure", "success"):
                with self.subTest(job=job, state=state):
                    self.results[job]["result"] = state
                    self.assertIn(f"{job}: expected skipped, got {state}", self.check())
            self.results[job]["result"] = "skipped"

    def test_article_benchmark_pr_needs_only_matrix_and_core(self):
        self.skip_full_jobs()
        result = self.results
        result["impact"]["outputs"]["article_baseline"] = "true"
        for job in ("compose-core", "compose-images"):
            result[job]["result"] = "success"
        self.assertEqual(self.check(), [])
        self.assertEqual(ci["check_compose"]("pull_request", result, "2"), [])
        result["compose-core"]["result"] = "skipped"
        self.assertIn("compose-core: expected success, got skipped", self.check())
        for invalid in ("", "False"):
            result["impact"]["outputs"]["article_baseline"] = invalid
            self.assertIn("impact: missing or invalid article_baseline selection", self.check())

    def test_protected_compose_check_requires_every_lane_and_current_attempt(self):
        result = self.results
        result["impact"]["result"] = "skipped"
        self.assertEqual(ci["check_compose"]("workflow_dispatch", result, "2"), [])
        for lane in ci["COMPOSE_LANES"]:
            job = result.pop(lane)
            self.assertIn(f"{lane}: expected success, got missing", ci["check_compose"]("workflow_dispatch", result, "2"))
            result[lane] = job
            job["result"] = "success"
            job["outputs"]["attempt"] = "1"
            self.assertIn(f"{lane}: evidence must come from attempt 2", ci["check_compose"]("workflow_dispatch", result, "2")[0])
            job["outputs"]["attempt"] = "2"
        result["compose"]["outputs"]["attempt"] = "1"
        self.assertIn("compose: evidence must come from attempt 2; re-run all jobs", self.check("workflow_dispatch"))

    def test_full_runs_fail_on_unsuccessful_or_skipped_lanes(self):
        self.results["impact"]["result"] = "skipped"
        for event in ("schedule", "workflow_dispatch"):
            self.assertEqual(self.check(event), [])
            for job in ("compose-images", *ci["COMPOSE_LANES"], "coverage", "service-images", "registry-image"):
                for state in ("failure", "cancelled", "skipped"):
                    with self.subTest(event=event, job=job, state=state):
                        self.results[job]["result"] = state
                        self.assertIn(f"{job}: expected success, got {state}", self.check(event))
                self.results[job]["result"] = "success"
