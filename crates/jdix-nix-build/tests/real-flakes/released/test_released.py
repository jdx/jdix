import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent)]
import released  # noqa: E402
import scoreboard  # noqa: E402

COHORT = "# id\trepository\tcommit\n01\texample/one\t{}\n02\texample/two\t{}\n".format("a" * 40, "b" * 40)
EVALUATES = {"status": "ok", "drv_path": "/nix/store/x.drv"}
WORKS = {"cold": {"status": "ok"}, "warm": {"status": "ok"}, "smoke": {"status": "ok"}}
TRUST = "error: a link leads to nothing, so nobody can tell whose files it names"

# Invented results: two projects, six selections, four of them realized.
COMPARE = {
    "nix-01": {"01/package.-": {"nix": EVALUATES}, "01/shell.-": {"nix": EVALUATES},
               "01/package.docs": {"nix": EVALUATES}},
    "nix-02": {"02/app.-": {"nix": {"status": "error"}}, "02/shell.-": {"nix": EVALUATES},
               "02/package.-": {"nix": EVALUATES}},
}
NIX = {
    "nix-01": {"01/package.-": WORKS, "01/shell.-": WORKS},
    "nix-02": {"02/package.-": {"cold": {"status": "error", "stage": "prime"}},
               "02/shell.-": {"cold": {"status": "error"}}},
}
BUILD = {
    "build-01": {"01/package.-": {"build": {"rc": 0}, "run": {"status": "ok"}},
                 "01/shell.-": {"build": {"rc": 1, "error": TRUST}}},
    "build-02": {"02/package.-": {"build": {"rc": 0}, "run": {"status": "build only"}},
                 "02/shell.-": {"build": {"rc": 124, "error": ""}}},
}
EVAL = {
    "eval-01": {"01/package.-": {"rc": 0, "same": True}, "01/shell.-": {"rc": 0, "same": True},
                "01/package.docs": {"rc": 0, "same": False}},
    "eval-02": {"02/app.-": {"rc": 0, "same": None}, "02/shell.-": {"rc": 1, "same": False},
                "02/package.-": {"rc": 0, "same": True}},
}
TOTALS = """\
| Measure | jdix 9.9.9 | Nix 2.36.0 |
|---|---|---|
| Selections that evaluate, of 6 | 5 | 5 |
| Same derivation as Nix, of the 5 that Nix evaluates | 3 | – |
| Other derivation than Nix | 1 | – |
| Built selections that work, of 4 | 2 | 2 (4 tried, 1 of them failed in the harness) |
| **Of the 2 that work with Nix, also work with jdix** | **1 (50%)** | – |
| Work with only one of the two | 1 | 1 |"""
PROJECTS = """\
| # | Project | Evaluates, jdix / Nix | Works, jdix / Nix | What stops jdix |
|---|---|---|---|---|
| 01 | example/one | 3 / 3 of 3 | 1 / 2 of 2 | shell: asks for trust (dangling link) |
| 02 | example/two | 2 / 2 of 3 | 1 / 0 of 2 | shell: time limit (Nix fails too) |"""


class ReleasedTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.work = self.root / "work"
        for name in ("done", "in"):
            (self.work / name).mkdir(parents=True)
        (self.work / "version").write_text("9.9.9\n")
        (self.root / "selections.tsv").write_text(
            "01\tpackage\t-\t--version\ty\t\n01\tpackage\tdocs\t-\tn\t\n01\tshell\t-\t-\ty\t\n02\tapp\t-\t--help\ty\t\n"
            "02\tpackage\t-\t-\ty\t\n02\tshell\t-\t-\ty\t\n")
        (self.root / "cohort.tsv").write_text(COHORT + "03\texample/without-selections\tc\n")
        patch = mock.patch.object(released, "HERE", self.root / "released")
        patch.start()
        self.addCleanup(patch.stop)

    def finish(self, tasks, name, attempt="1"):
        for task, rows in tasks.items():
            out = self.work / "out" / f"{task}.{attempt}" / "out"
            out.mkdir(parents=True, exist_ok=True)
            (out / f"{name}.json").write_text(json.dumps(rows))
            (self.work / "done" / task).write_text(f"out/{task}.{attempt}\n")

    def nix_results(self):
        """The invented results of Nix, as recorded for the invented comparison."""
        selections = {s.key: s for chosen in released.read_selections().values() for s in chosen}
        compared = {key: row for rows in COMPARE.values() for key, row in rows.items()}
        return {task: {key: dict(row, comparison=scoreboard.comparison_id(selections[key], compared[key], "nix"))
                       for key, row in rows.items()} for task, rows in NIX.items()}

    def test_report_regenerates_the_tables_of_the_page(self):
        for name, tasks in (("compare", COMPARE), ("nix", self.nix_results()), ("build", BUILD), ("eval", EVAL)):
            self.finish(tasks, name)
        page = self.root / "page.md"
        block = "<!-- begin {0}: released.py report -->\n{1}\n<!-- end {0} -->"
        text = "# Title\n\n{}\n\nProse stays.\n\n{}\n"
        page.write_text(text.format(block.format("totals", "old"), block.format("projects", "old")))
        for _ in range(2):  # a second report changes nothing
            released.report(self.work, page)
            self.assertEqual(page.read_text(),
                             text.format(block.format("totals", TOTALS), block.format("projects", PROJECTS)))

    def test_results_of_another_comparison_do_not_count(self):
        rows = {key: row for part in self.nix_results().values() for key, row in part.items()}
        compared = {key: row for part in COMPARE.values() for key, row in part.items()}
        self.assertEqual(released.current(rows, compared), rows)
        compared["01/shell.-"] = {"nix": {"status": "error"}}
        self.assertNotIn("01/shell.-", released.current(rows, compared))

    def test_only_the_attempt_that_finished_counts(self):
        self.finish({"eval-01": {"01/shell.-": {"rc": 1}}}, "eval", attempt="1")
        self.finish({"eval-01": {"01/shell.-": {"rc": 0}}}, "eval", attempt="2")
        self.assertEqual(released.results(self.work, "eval"), {"01/shell.-": {"rc": 0}})

    def test_a_task_counts_only_for_its_project_and_after_nix(self):
        self.finish({"nix-01": {}}, "compare")
        self.finish({"build-01": {"01/shell.-": {"build": {"rc": 0}}, "02/shell.-": {"build": {"rc": 0}}}}, "build")
        self.assertEqual(list(released.results(self.work, "build")), ["01/shell.-"])
        later = (self.work / "done" / "build-01").stat().st_mtime + 10
        os.utime(self.work / "done" / "nix-01", (later, later))
        self.assertEqual(released.results(self.work, "build"), {})

    def test_a_declared_program_that_is_missing_is_a_failure(self):
        logs = self.root / "out" / "logs"
        logs.mkdir(parents=True)
        (logs / "package.-.build.out").write_text(f"{self.root}\n")
        job = {"tag": "package.-", "kind": "package", "fragment": "", "smoke": "--version"}
        with (mock.patch.object(released, "OUT", self.root / "out"), mock.patch.dict(os.environ, VERSION="9.9.9"),
              mock.patch.object(released, "execute", return_value=(0, 1.0)),
              mock.patch.object(released, "error_line", return_value="")):
            for declared, status in ((None, "no program"), ("one", "error"), (False, "error")):
                result = released.build_selection(dict(job, program=declared), 1)
                self.assertEqual(result["run"]["status"], status)

    def test_plan_takes_programs_and_derivations_from_nix(self):
        compared = {
            "01/package.-": {"nix_attribute": "packages.s.default", "mainProgram": "one", "nix": EVALUATES},
            "01/package.docs": {"nix_attribute": "packages.s.docs", "nix": EVALUATES},
            "01/shell.-": {"nix_attribute": None, "nix": {"status": "absent"}},
            "02/app.-": {"nix_attribute": "apps.s.default", "nix": dict(EVALUATES, program="/nix/store/y/bin/two")},
        }
        tasks, expected = released.plan(compared, scoreboard.read_selections(self.root / "selections.tsv"),
                                        released.read_cohort(self.root / "cohort.tsv"))
        self.assertEqual({name: [job["key"] for job in jobs] for name, jobs in tasks.items()},
                         {"build-01": ["01/package.-", "01/shell.-"], "build-02": ["02/app.-"]})
        self.assertEqual(tasks["build-01"][0]["program"], "one")
        self.assertEqual({key: (row["leaf"], row["value"]) for key, row in expected.items()}, {
            "01/package.-": ("drvPath", "/nix/store/x.drv"), "01/package.docs": ("drvPath", "/nix/store/x.drv"),
            "02/app.-": ("program", "/nix/store/y/bin/two")})
        (self.work / "in" / "tasks.json").write_text(json.dumps(tasks))
        self.assertEqual(released.list_tasks(self.work, "jdix", "small", []),
                         ["build-01", "eval-01", "build-02", "eval-02"])
        self.assertEqual(released.list_tasks(self.work, "nix", "small", ["02"]), ["nix-02"])
        self.assertEqual(released.list_tasks(self.work, "nix", "large", []), [])

    def test_the_committed_page_has_both_blocks(self):
        page = (HERE.parent / "SCOREBOARD.md").read_text()
        for name in ("totals", "projects"):
            self.assertIn("| new |", released.replace_block(page, name, "| new |"))


if __name__ == "__main__":
    unittest.main()
