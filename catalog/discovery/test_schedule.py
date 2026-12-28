"""Offline tests for the public registry hint and resumable pair order."""

from hashlib import sha256
import io
import json
from pathlib import Path
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from catalog.discovery import registry_hints as hints, schedule
from catalog.discovery.capture import digest


DATA = b'backends = ["github:example/tool"]\n'
NAME = "registry/tool.toml"
SHA = digest(b"tool.toml\0" + sha256(DATA).digest())


def archive(*entries):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz") as bundle:
        for name, kind, body in entries:
            item = tarfile.TarInfo(f"mise-{hints.REVISION}/{name}")
            item.type = kind
            item.size = len(body)
            bundle.addfile(item, io.BytesIO(body))
    data.seek(0)
    return data


class Registry(unittest.TestCase):
    @patch.object(hints, "REGISTRY_SHA256", SHA)
    @patch.object(hints.http.client, "HTTPSConnection")
    def test_fetch_is_public_bounded_and_pinned(self, connect):
        request = connect.return_value
        response = request.getresponse.return_value
        response.status = 200
        response.read1.side_effect = archive((NAME, tarfile.REGTYPE, DATA)).read1
        registry = hints.fetch()
        connect.assert_called_once_with("codeload.github.com", timeout=20)
        request.request.assert_called_once_with("GET", f"/jdx/mise/tar.gz/{hints.REVISION}")
        self.assertEqual(registry["tool"]["backends"], ["github:example/tool"])
        response.status = 302
        with self.assertRaisesRegex(ValueError, "302"):
            hints.fetch()
        response.status = 200
        for cap in ("ARCHIVE_LIMIT", "TAR_LIMIT", "REGISTRY_LIMIT"):
            response.read1.side_effect = archive((NAME, tarfile.REGTYPE, DATA)).read1
            with self.subTest(cap=cap), patch.object(hints, cap, 8), self.assertRaises(ValueError):
                hints.fetch()

    @patch.object(hints, "REGISTRY_SHA256", SHA)
    def test_unexpected_data_never_becomes_a_hint(self):
        valid = NAME, tarfile.REGTYPE, DATA
        for extra in (valid, ("registry/sub/test.toml", tarfile.REGTYPE, DATA),
                      ("registry/test.toml", tarfile.SYMTYPE, b""),
                      ("registry/test.toml", tarfile.LNKTYPE, b""),
                      ("registry/../test.toml", tarfile.REGTYPE, DATA),
                      ("registry/test.toml", tarfile.REGTYPE, b"x" * 16385)):
            with self.subTest(extra=extra[:2]), self.assertRaises(ValueError):
                hints.registry(archive(valid, extra))
        with self.assertRaisesRegex(ValueError, "digest"):
            hints.registry(archive((NAME, tarfile.REGTYPE, b"bad TOML")))

    @patch.object(hints.http.client, "HTTPSConnection")
    def test_invalid_registry_falls_back_before_toml_parsing(self, connect):
        response = connect.return_value.getresponse.return_value
        response.status = 200
        for payload in (io.BytesIO(b"invalid gzip"), archive((NAME, tarfile.REGTYPE, DATA))):
            response.read1.side_effect = payload.read1
            with patch.object(hints.sys, "stderr", new_callable=io.StringIO) as warning:
                self.assertEqual(hints.optional_registry(), {})
                self.assertIn("ordinary order", warning.getvalue())

    def test_exact_match_only(self):
        registry = {"tool": dict(backends=[dict(full="aqua:Example/Tool")])}
        good = dict(program="tool", homepage="https://github.com/example/tool/releases")
        self.assertEqual(hints.matches(registry, {"tool": good}), {"tool"})
        for change in (dict(program="other"), dict(changelog="https://github.com/org/tool"),
                       dict(homepage="https://github.com/example/tooled")):
            self.assertFalse(hints.matches(registry, {"tool": dict(good, **change)}))
        registry["tool"]["bins"] = ["other"]
        self.assertFalse(hints.matches(registry, {"tool": good}))


class Order(unittest.TestCase):
    def test_pairs_only_move_forward(self):
        systems = ("aarch64-darwin", "x86_64-linux")
        attrs = sorted((schedule.bucket_for(f"tool{i}"), f"tool{i}") for i in range(22))
        queue = [(bucket, attr, system) for bucket, attr in attrs for system in systems]
        head, tail = attrs[0][1], attrs[-1][1]
        anchors = json.loads(schedule.freeze({}, queue, {head, tail}))["anchors"]
        # The head pair is already ahead of the protected block. The tail
        # pair moves up to follow it.
        self.assertEqual(anchors, {tail: attrs[8][1]})
        names = [attr for _, attr, _ in schedule.ordered(queue, anchors)]
        self.assertEqual(names[:2], [head, head])
        self.assertEqual(names[18:20], [tail, tail])

    def test_later_pairs_stay_behind_a_pair_at_the_insertion_point(self):
        systems = ("aarch64-darwin", "x86_64-linux")
        attrs = [attr for _, attr in sorted((schedule.bucket_for(f"tool{i}"), f"tool{i}") for i in range(22))]
        queue = [(schedule.bucket_for(attr), attr, system) for attr in attrs for system in systems]
        # Eight ordinary pairs, A, one ordinary pair, then B and C.
        a, b, c = attrs[8], attrs[10], attrs[11]
        raw = schedule.freeze({}, queue, {a, b, c})
        anchors = schedule.restore(raw, digest(raw), {})
        self.assertEqual(anchors, {b: a, c: a})
        names = [attr for _, attr, _ in schedule.ordered(queue, anchors)]
        self.assertEqual(names[16:18], [a, a])
        self.assertEqual(set(names[18:22]), {b, c})

    def test_three_system_groups_are_promoted_within_page_limits(self):
        systems = ("aarch64-darwin", "aarch64-linux", "x86_64-linux")
        attrs = [attr for _, attr in sorted((schedule.bucket_for(f"tool{i}"), f"tool{i}") for i in range(18))]
        queue = [(schedule.bucket_for(attr), attr, system) for attr in attrs for system in systems]
        first_urgent, second_urgent = attrs[-2], attrs[-1]
        raw = schedule.freeze({}, queue, {first_urgent, second_urgent})
        anchors = schedule.restore(raw, digest(raw), {})
        # Five ordinary 3-system tools (15 jobs) precede each promoted 3-system tool
        # so each page stays within the 20-job and 4-preferred-job limits.
        self.assertEqual(anchors, {first_urgent: attrs[4], second_urgent: attrs[9]})
        ordered = schedule.ordered(queue, anchors)
        pages = list(schedule.pages(ordered, anchors, limit=20))
        self.assertTrue(all(len(page) <= 20 for page in pages))
        self.assertEqual(len(pages[0]), 18)
        self.assertEqual([attr for _, attr, _ in pages[0][-3:]], [first_urgent] * 3)
        self.assertEqual(len(pages[1]), 18)
        self.assertEqual([attr for _, attr, _ in pages[1][-3:]], [second_urgent] * 3)

    def test_mixed_ordinary_group_sizes_do_not_stop_promotion(self):
        three = ("aarch64-darwin", "aarch64-linux", "x86_64-linux")
        two = ("aarch64-darwin", "x86_64-linux")
        attrs = [attr for _, attr in sorted((schedule.bucket_for(f"mix{i}"), f"mix{i}") for i in range(12))]
        # Ordinary group sizes: 3, 3, 3, 3, 2 (=14), then 3, 3, ... so 14 + 3 > 16.
        sizes = {attrs[4]: two}
        queue = [(schedule.bucket_for(attr), attr, system) for attr in attrs for system in sizes.get(attr, three)]
        urgent = attrs[-1]
        raw = schedule.freeze({}, queue, {urgent})
        anchors = schedule.restore(raw, digest(raw), {})
        self.assertEqual(anchors, {urgent: attrs[4]})
        pages = list(schedule.pages(schedule.ordered(queue, anchors), anchors, limit=20))
        self.assertTrue(all(len(page) <= 20 for page in pages))
        self.assertIn(urgent, [attr for _, attr, _ in pages[0]])

    def test_checkpoint_binding(self):
        source = {"evaluation": 88}
        raw = schedule.freeze(source, [], set())
        pin = {"order_sha256": digest(raw)}
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertIsNone(schedule.load(root, {}, source))
            with self.assertRaisesRegex(ValueError, "missing"):
                schedule.load(root, pin, source)
            path = root / f"order-{digest(raw)}.json"
            path.write_bytes(raw)
            with patch.object(hints, "REVISION", "c" * 40):
                self.assertEqual(schedule.load(root, pin, source), (raw, digest(raw)))
            with self.assertRaisesRegex(ValueError, "different release"):
                schedule.load(root, pin, {})
            with self.assertRaisesRegex(ValueError, "changed"):
                schedule.load(root, {}, source)
            path.write_bytes(raw + b" ")
            with self.assertRaisesRegex(ValueError, "changed"):
                schedule.load(root, pin, source)
        for anchors in ({"x": "x"}, {"x": "y", "y": "z"}, {"x": ".."}, dict.fromkeys("abc", "z")):
            bad = json.dumps(dict(json.loads(raw), anchors=anchors)).encode()
            with self.assertRaisesRegex(ValueError, "invalid scheduling"):
                schedule.restore(bad, digest(bad), source)
