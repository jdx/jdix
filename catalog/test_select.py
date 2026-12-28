import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from catalog import build, rows, select


def row(tool, version="1", system="x86_64-linux"):
    return {
        "tool": tool, "version": version, "system": system, "attr": tool, "output": "out",
        "flake": {"type": "github", "owner": "o", "repo": "r", "rev": "a" * 40},
        "store_path": f"/nix/store/{'0' * 32}-{tool}-{version}-{system}",
    }


class SelectTest(unittest.TestCase):
    def test_changed_keeps_only_new_or_edited_rows_in_head_order(self):
        base = [row("a"), row("b"), row("c")]
        edited = dict(row("b"), store_path=f"/nix/store/{'1' * 32}-b")
        head = [row("a"), edited, row("c"), row("d")]
        self.assertEqual(select.changed(head, base), [edited, row("d")])
        self.assertEqual(select.changed(base, base), [])

    def test_sample_is_fixed_per_system_and_stable_as_rows_are_added(self):
        linux = [row(f"t{i}") for i in range(20)]
        darwin = [row(f"t{i}", system="aarch64-darwin") for i in range(20)]
        rows = linux + darwin
        chosen = select.sample(rows)
        self.assertEqual(len(chosen), 2 * select.SAMPLE)
        self.assertEqual(select.sample(list(reversed(rows))), list(reversed(chosen)))
        self.assertEqual({r["system"] for r in chosen}, {"x86_64-linux", "aarch64-darwin"})
        # A new row displaces a sampled one only if it ranks ahead of it.
        grown = select.sample(rows + [row("new")])
        self.assertGreaterEqual(len({json.dumps(r) for r in grown} & {json.dumps(r) for r in chosen}),
                                2 * select.SAMPLE - 1)
        self.assertEqual(select.sample(rows[:2]), rows[:2])

    def test_partial_adds_the_sample_without_duplicates(self):
        base = [row(f"t{i}") for i in range(10)]
        head = base + [row("new")]
        sampled = select.sample(head)
        chosen = select.partial(head, base)
        self.assertIn(row("new"), chosen)
        self.assertTrue(all(r in chosen for r in sampled))
        self.assertEqual(len(chosen), len({json.dumps(r) for r in chosen}))
        self.assertEqual(chosen, [r for r in head if r in chosen])


class LeftOutTest(unittest.TestCase):
    def test_a_tool_goes_with_all_its_rows_on_that_system(self):
        rows = [row(f"t{i}") for i in range(200)] + [row("t1", "2"), row("t1", system="aarch64-darwin")]
        out = select.left_out(rows, [{"row": row("t1", "2"), "reason": "gone"}])
        self.assertEqual(out, [{"row": row("t1"), "reason": "2 is left out"},
                               {"row": row("t1", "2"), "reason": "gone"}])
        self.assertEqual(select.left_out(rows, []), [])

    def test_stops_above_one_percent(self):
        rows = [row(f"t{i}") for i in range(299)]
        failed = [{"row": r, "reason": "gone"} for r in rows]
        self.assertEqual(len(select.left_out(rows, failed[:2] + failed[:1])), 2)
        with self.assertRaisesRegex(ValueError, "3 of 299 rows are unusable, more than 1%: t0 on"):
            select.left_out(rows, failed[:3])
        with self.assertRaises(ValueError):
            select.left_out(rows[:99], failed[:1])

    def test_refuses_a_row_that_is_not_approved(self):
        rows = [row(f"t{i}") for i in range(200)]
        with self.assertRaisesRegex(ValueError, "not an approved row"):
            select.left_out(rows, [{"row": row("t1", "9"), "reason": "gone"}])

    def test_writes_one_line_for_the_job_output(self):
        rows = [row(f"t{i}") for i in range(200)]
        with tempfile.TemporaryDirectory() as tmp:
            paths = [Path(tmp, name) for name in ("rows", "failed")]
            paths[0].write_text(json.dumps(rows))
            paths[1].write_text(json.dumps([{"row": rows[5], "reason": "a\nb\u2028c"}]))
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                select.main(["left-out", *map(str, paths)])
        self.assertEqual(len(output.getvalue().splitlines()), 1)
        self.assertEqual(json.loads(output.getvalue()), [{"row": rows[5], "reason": "a\nb\u2028c"}])


class OutsideTest(unittest.TestCase):
    head = [row(f"t{i}") for i in range(400)] + [row("new")]

    def failed(self, *rows, outside=True):
        return [{"row": r, "reason": "gone", "outside": outside} for r in rows]

    def test_excuses_known_rows_of_this_part_within_the_limit(self):
        base = self.head[:-1]
        for part, count, limit in ((0, 1, 4), (1, 2, 2)):
            allowed = select.excusable(self.head, base, part, count)
            self.assertEqual(allowed["limit"], limit)
            self.assertNotIn(row("new"), allowed["rows"])
            failed = self.failed(*allowed["rows"][:limit + 1])
            self.assertEqual(select.outside(failed[:limit], allowed), failed[:limit])
            with self.assertRaisesRegex(ValueError, "more than"):
                select.outside(failed, allowed)
        self.assertEqual(select.excusable(self.head, [], 0, 1)["rows"], [])

    def test_a_new_row_or_another_failure_still_fails(self):
        allowed = select.excusable(self.head, self.head[:-1], 0, 1)
        with self.assertRaisesRegex(ValueError, "new 1 on x86_64-linux is new here"):
            select.outside(self.failed(row("t1"), row("new")), allowed)
        with self.assertRaisesRegex(ValueError, "t2 1 on x86_64-linux was delivered but does not install"):
            select.outside(self.failed(row("t1")) + self.failed(row("t2"), outside=False), allowed)

    def test_unreadable_known_rows_excuse_nothing(self):
        def approved(cli, review=None, store=None):
            if review is not None:
                raise RuntimeError("unavailable")
            return json.dumps(self.head).encode()

        with patch.object(rows, "approved", approved), contextlib.redirect_stderr(io.StringIO()):
            allowed = build.excusable(Path("cli"), Path("known.json"), (0, 1), Path("store"))
        self.assertEqual(allowed, {"rows": [], "limit": 4})


class ShardTest(unittest.TestCase):
    def test_shards_partition_each_system_into_contiguous_runs(self):
        rows = [row(f"t{i}") for i in range(7)] + [row(f"d{i}", system="aarch64-darwin") for i in range(3)]
        for count in (1, 2, 3, 4):
            parts = [select.shard(rows, index, count) for index in range(count)]
            self.assertEqual(sorted(json.dumps(r) for part in parts for r in part),
                             sorted(json.dumps(r) for r in rows))
            for part in parts:
                linux = [rows.index(r) for r in part if r["system"] == "x86_64-linux"]
                self.assertEqual(linux, list(range(linux[0], linux[0] + len(linux))) if linux else [])
        self.assertEqual(select.shard(rows, 0, 1), rows)

    def test_parts_cover_every_chosen_row_when_jobs_choose_differently(self):
        head = [row(f"t{i}") for i in range(10)]
        partial = [head[2], head[3], head[4], head[8]]
        for count in (2, 3):
            for chosen_by in ([partial] * count, [partial, head] + [partial] * (count - 2),
                              [head, partial] + [partial] * (count - 2)):
                covered = [r for index, chosen in enumerate(chosen_by)
                           for r in select.owned(head, chosen, index, count)]
                self.assertTrue(all(r in covered for r in partial))

    def test_host_rows_counts_this_hosts_rows(self):
        rows = [
            row("a"),
            {"preferred": row("a", version="2")},
            {"preferred": row("b", system="aarch64-darwin")},
            row("c", system="x86_64-darwin"),
        ]
        for host, expected in (("x86_64-linux", 2), ("aarch64-darwin", 1), ("aarch64-linux", 0)):
            stdout = io.StringIO()
            with tempfile.NamedTemporaryFile("w", suffix=".json") as file, \
                    patch("catalog.select.host_system", return_value=host), \
                    contextlib.redirect_stdout(stdout):
                json.dump(rows, file)
                file.flush()
                select.main(["host-rows", file.name])
            self.assertEqual(int(stdout.getvalue()), expected)

    def test_host_system_recognizes_supported_platforms(self):
        for pair, expected in (
            (("Linux", "x86_64"), "x86_64-linux"),
            (("Linux", "aarch64"), "aarch64-linux"),
            (("Darwin", "arm64"), "aarch64-darwin"),
            (("Darwin", "x86_64"), None),
        ):
            with patch("platform.system", return_value=pair[0]), patch("platform.machine", return_value=pair[1]):
                self.assertEqual(select.host_system(), expected)

    def test_host_rows_fails_on_an_unsupported_host(self):
        stderr = io.StringIO()
        with patch("catalog.select.host_system", return_value=None), \
                contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit) as exit:
            select.main(["host-rows", "rows.json"])
        self.assertIn("unsupported catalog check host", str(exit.exception.code))


class CheckRowsTest(unittest.TestCase):
    head = [row(f"t{i}") for i in range(10)] + [{"preferred": row("t10")}]

    def setUp(self):
        host = patch("catalog.select.host_system", return_value="x86_64-linux")
        host.start()
        self.addCleanup(host.stop)

    def approved(self, base):
        def fetch(cli, review=None, store=None):
            if review is None:
                return json.dumps(self.head).encode()
            if base is None:
                raise ValueError("unavailable")
            return json.dumps(base).encode()
        return patch("catalog.rows.approved", side_effect=fetch)

    def test_branch_builds_check_every_row(self):
        with self.approved(None):
            self.assertEqual(len(build.check_rows(Path("cli"))), len(self.head))

    def test_pull_requests_check_new_rows_and_the_sample(self):
        with self.approved(self.head[:5]), contextlib.redirect_stderr(io.StringIO()):
            chosen = build.check_rows(Path("cli"), Path("base.json"))
        self.assertIn(row("t10"), chosen)
        self.assertLess(len(chosen), len(self.head))

    def test_a_shard_applies_after_selection(self):
        with self.approved(None):
            first = build.check_rows(Path("cli"), shard=(0, 2))
            second = build.check_rows(Path("cli"), shard=(1, 2))
        self.assertEqual(first + second, [rows.resolution(r) for r in self.head])

    def test_a_part_may_be_empty_but_the_host_catalog_may_not(self):
        with self.approved(self.head[:5]), contextlib.redirect_stderr(io.StringIO()):
            parts = [build.check_rows(Path("cli"), Path("base.json"), (i, 20)) for i in range(20)]
        self.assertIn([], parts)
        with patch("catalog.select.host_system", return_value="aarch64-darwin"), self.approved(None):
            with self.assertRaisesRegex(ValueError, "no approved outputs for aarch64-darwin"):
                build.check_rows(Path("cli"))

    def test_an_unreadable_base_checks_every_row(self):
        stderr = io.StringIO()
        with self.approved(None), contextlib.redirect_stderr(stderr):
            chosen = build.check_rows(Path("cli"), Path("base.json"))
        self.assertEqual(len(chosen), len(self.head))
        self.assertIn("Checking every row", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
