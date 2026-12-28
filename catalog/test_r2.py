import contextlib
import hashlib
import http.client
import io
import json
from pathlib import Path
import subprocess
import tempfile
from threading import Barrier
import unittest
from unittest.mock import MagicMock, Mock, patch

from catalog import build, r2, rows


KEY_ID = "a" * 64
PREFIX = f"v1/{KEY_ID}"
STABLE = f"{PREFIX}/stable.json"
EXPIRES = 200


def compact(value):
    return json.dumps(value, separators=(",", ":")).encode()


def pointer(sequence, snapshot_id):
    return compact({"sequence": sequence, "snapshot_sha256": snapshot_id})


def etag(bytes_):
    return f'"{hashlib.md5(bytes_, usedforsecurity=False).hexdigest()}"'


class PublisherTest(unittest.TestCase):
    def prepare(self, count=1, extra=()):
        shards = {}
        for i in range(count):
            data = compact([i])
            shards[f"shards/{hashlib.sha256(data).hexdigest()}"] = data
        self.shard = next(iter(shards))
        # One bucket lists the shards. Any extra buckets are empty lists of
        # distinct, published content, standing in for unchanged buckets.
        bucket = compact([{"sha256": name.split("/")[1]} for name in shards])
        buckets = {f"buckets/{hashlib.sha256(bucket).hexdigest()}": bucket}
        for data in extra:
            buckets[f"buckets/{hashlib.sha256(data).hexdigest()}"] = data
        self.bucket_keys = list(buckets)
        root = compact({"buckets": [name.split("/")[1] for name in buckets]})
        root_id = hashlib.sha256(root).hexdigest()
        snapshot = compact({"sequence": 2, "root_sha256": root_id, "expires": EXPIRES})
        snapshot_id = hashlib.sha256(snapshot).hexdigest()
        self.candidate = pointer(2, snapshot_id)
        self.previous = pointer(1, "b" * 64)
        self.immutable = {
            **shards,
            **buckets,
            f"roots/{root_id}": root,
            f"snapshots/{snapshot_id}/snapshot.json": snapshot,
            f"snapshots/{snapshot_id}/snapshot.sig": b"s" * 64,
        }
        for key, data in (self.immutable | {"stable.json": self.candidate}).items():
            path = self.feed / key
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        (self.feed / "shards" / ("c" * 64)).write_bytes(b"prior artifact")

    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.mirror = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        self.feed = self.mirror / PREFIX
        self.prepare()
        self.bucket = {}
        self.puts = []
        self.public_reads = []
        self.before_put = lambda key: None
        self.after_put = lambda key: None
        self.public_response = self.serve
        self.now = stack.enter_context(patch.object(r2.time, "time", return_value=100))
        stack.enter_context(patch.dict(r2.os.environ, {
            "PATH": "/usr/bin",
            "R2_ACCOUNT_ID": "d" * 32,
            "AWS_ACCESS_KEY_ID": "test",
            "AWS_SECRET_ACCESS_KEY": "test",
            "AWS_ENDPOINT_URL_S3": "https://ignored.invalid",
            "AWS_DEFAULT_REGION": "ignored",
        }))
        stack.enter_context(patch.object(r2.subprocess, "run", side_effect=self.aws))
        stack.enter_context(patch.object(r2, "HTTPSConnection", side_effect=self.connect))

    def aws(self, argv, *, env, capture_output, timeout, check):
        self.assertEqual(argv[:5], [
            "aws", "--endpoint-url", f"https://{'d' * 32}.r2.cloudflarestorage.com",
            "--region", "auto",
        ])
        self.assertNotIn("AWS_ENDPOINT_URL_S3", env)
        self.assertNotIn("AWS_DEFAULT_REGION", env)
        self.assertEqual(env["AWS_MAX_ATTEMPTS"], "1")
        self.assertEqual(env["AWS_CONFIG_FILE"], r2.os.devnull)
        self.assertTrue(capture_output)
        self.assertGreater(timeout, 0)
        self.assertFalse(check)
        operation, _, bucket, _, key, *args = argv[argv.index("s3api") + 1:]
        self.assertEqual(bucket, "mise-nix-index")
        self.assertTrue(key.startswith(f"{PREFIX}/"))

        def error(code, action):
            message = f"An error occurred ({code}) when calling the {action} operation:"
            return subprocess.CompletedProcess(argv, 254, b"", message.encode())

        if operation == "get-object":
            if key not in self.bucket:
                return error("NoSuchKey", "GetObject")
            flag, range_, path = args
            self.assertEqual(flag, "--range")
            self.assertTrue(range_.startswith("bytes=0-"))
            data = self.bucket[key]
            Path(path).write_bytes(data[:int(range_.split("-")[1]) + 1])
            return subprocess.CompletedProcess(argv, 0, compact({"ETag": etag(data)}), b"")

        self.assertEqual(operation, "put-object")
        self.assertEqual(args[0], "--body")
        data = Path(args[1]).read_bytes()
        condition = tuple(args[2:4])
        cache_control = args[args.index("--cache-control") + 1]
        self.puts.append((key, condition, cache_control))
        hook_error = self.before_put(key)
        if hook_error:
            return error(hook_error, "PutObject")
        existing = self.bucket.get(key)
        if condition[0] == "--if-match":
            self.assertEqual(key, STABLE)
            allowed = existing is not None and etag(existing) == condition[1]
        else:
            self.assertEqual(condition, ("--if-none-match", "*"))
            allowed = existing is None
        if not allowed:
            return error("PreconditionFailed", "PutObject")
        self.bucket[key] = data
        self.after_put(key)
        return subprocess.CompletedProcess(argv, 0, b"{}", b"")

    def serve(self, key):
        return (200, self.bucket[key]) if key in self.bucket else (404, b"")

    def connect(self, host, *, timeout):
        self.assertEqual(host, "nix.jdx.dev")
        self.assertGreater(timeout, 0)
        connection = Mock()

        def request(method, path, *, headers):
            self.assertEqual(method, "GET")
            self.assertEqual(headers["User-Agent"], "mise-pkg")
            self.assertEqual(headers["Cache-Control"], "no-cache")
            self.assertTrue(path.startswith(f"/{PREFIX}/"))
            key = path[1:]
            self.public_reads.append(key)
            status, data = self.public_response(key)
            response = io.BytesIO(data)
            response.status = status
            connection.getresponse.return_value = response

        connection.request.side_effect = request
        return connection

    def publish(self, previous=None):
        r2.publish(self.mirror, KEY_ID, previous, EXPIRES)

    def test_bootstrap_creates_only_referenced_objects_and_verifies_pointer(self):
        self.assertIsNone(r2.get_pointer(KEY_ID))
        self.publish()
        expected = {f"{PREFIX}/{key}": data for key, data in self.immutable.items()}
        self.assertEqual(self.bucket, expected | {STABLE: self.candidate})
        self.assertEqual(self.public_reads, [*expected, STABLE])
        self.assertEqual(self.puts[-1], (STABLE, ("--if-none-match", "*"), "no-cache"))
        for key, condition, cache_control in self.puts[:-1]:
            self.assertEqual(condition, ("--if-none-match", "*"))
            self.assertEqual(cache_control, "public, max-age=31536000, immutable")
        self.assertEqual(r2.get_pointer(KEY_ID), self.candidate)

    def test_partial_immutable_writes_can_resume(self):
        self.bucket[STABLE] = self.previous
        failed_key = f"{PREFIX}/{list(self.immutable)[1]}"
        self.before_put = lambda key: "InternalError" if key == failed_key else None
        with self.assertRaisesRegex(RuntimeError, "InternalError"):
            self.publish(self.previous)
        self.assertEqual(set(self.bucket), {f"{PREFIX}/{self.shard}", STABLE})
        self.assertEqual(self.bucket[STABLE], self.previous)

        self.before_put = lambda key: None
        self.publish(self.previous)
        self.assertEqual(self.bucket[STABLE], self.candidate)
        self.assertEqual(self.puts[-1], (STABLE, ("--if-match", etag(self.previous)), "no-cache"))

    def test_parallel_shards_are_verified_before_signed_documents_and_pointer(self):
        count = 2 * r2.SHARD_WORKERS + 1
        self.prepare(count)
        barrier = Barrier(r2.SHARD_WORKERS, timeout=5)
        shards = sorted(f"{PREFIX}/{key}" for key in self.immutable if key.startswith("shards/"))

        def read(key):
            if key in shards[:-1]:
                # Each full batch must reach public verification concurrently.
                barrier.wait()
            return 200, self.bucket[key]

        self.public_response = read
        self.publish()
        self.assertCountEqual(self.public_reads[:count], shards)
        documents = [f"{PREFIX}/{key}" for key in self.immutable if not key.startswith("shards/")]
        self.assertEqual(self.public_reads[count:], [*documents, STABLE])
        self.assertEqual([key for key, *_ in self.puts[count:]], [*documents, STABLE])

    def test_failed_shard_stops_new_batches_and_preserves_previous_pointer(self):
        self.prepare(r2.SHARD_WORKERS + 2)
        self.bucket[STABLE] = self.previous
        shards = sorted(f"{PREFIX}/{key}" for key in self.immutable if key.startswith("shards/"))
        self.public_response = lambda key: (200, b"wrong" if key == shards[1] else self.bucket[key])
        with self.assertRaisesRegex(RuntimeError, "public bytes differ"):
            self.publish(self.previous)
        self.assertTrue(set(self.bucket) <= {STABLE, *shards[:r2.SHARD_WORKERS]})
        self.assertEqual(self.bucket[STABLE], self.previous)

        self.public_response = lambda key: (200, self.bucket[key])
        self.publish(self.previous)
        self.assertEqual(self.bucket[STABLE], self.candidate)

    def test_conflicting_immutable_bytes_prevent_channel_write(self):
        shard = f"{PREFIX}/{self.shard}"
        self.bucket[shard] = b"{}"
        with self.assertRaisesRegex(RuntimeError, "immutable R2 object differs"):
            self.publish()
        self.assertNotIn(STABLE, self.bucket)
        self.assertEqual(self.bucket[shard], b"{}")

    def test_public_immutable_mismatch_or_redirect_prevents_channel_write(self):
        for response, error in (((200, b"[]\n"), "public bytes differ"), ((302, b""), "HTTP 302")):
            with self.subTest(response=response):
                self.public_response = lambda key: response
                with self.assertRaisesRegex(RuntimeError, error):
                    self.publish()
                self.assertNotIn(STABLE, self.bucket)

    def test_competing_channel_write_leaves_remote_pointer_untouched(self):
        self.bucket[STABLE] = self.previous
        competing = pointer(3, "e" * 64)

        def compete(key):
            if key == STABLE:
                self.bucket[STABLE] = competing

        self.before_put = compete
        with self.assertRaisesRegex(RuntimeError, "PreconditionFailed"):
            self.publish(self.previous)
        self.assertEqual(self.bucket[STABLE], competing)
        self.assertEqual(self.puts[-1][1], ("--if-match", etag(self.previous)))
        self.assertNotIn(STABLE, self.public_reads)

    def test_lost_channel_response_confirms_identical_pointer_and_retries(self):
        def lose_response(key):
            if key == STABLE:
                raise subprocess.TimeoutExpired("aws", 60)

        self.after_put = lose_response
        self.publish()
        self.assertEqual(self.bucket[STABLE], self.candidate)
        self.assertEqual(self.public_reads[-1], STABLE)
        self.publish()
        self.assertEqual(sum(key == STABLE for key, _, _ in self.puts), 1)
        self.assertEqual(self.public_reads.count(STABLE), 2)

    def test_public_pointer_is_checked_after_successful_cas(self):
        self.bucket[STABLE] = self.previous
        self.public_response = lambda key: (200, self.previous if key == STABLE else self.bucket[key])
        with self.assertRaisesRegex(RuntimeError, "public bytes differ.*stable.json"):
            self.publish(self.previous)
        self.assertEqual(r2.get_pointer(KEY_ID), self.candidate)

    def test_expiration_is_rechecked_after_serving_verification(self):
        def read(key):
            self.now.return_value = EXPIRES
            return 200, self.bucket[key]

        self.public_response = read
        with self.assertRaisesRegex(RuntimeError, "expired before the channel write"):
            self.publish()
        self.assertNotIn(STABLE, self.bucket)
        self.assertEqual(len(self.puts), len(self.immutable))

    def test_missing_or_unexpected_previous_pointer_aborts_before_uploads(self):
        with self.assertRaisesRegex(RuntimeError, "differs from the trusted previous"):
            self.publish(self.previous)
        self.bucket[STABLE] = self.previous
        with self.assertRaisesRegex(RuntimeError, "differs from the trusted previous"):
            self.publish()
        self.assertEqual(self.puts, [])

    def previous_root(self, buckets, tamper=False):
        root = compact({"buckets": buckets})
        root_id = hashlib.sha256(root).hexdigest()
        snapshot = compact({"sequence": 1, "root_sha256": root_id, "expires": EXPIRES})
        snapshot_id = hashlib.sha256(snapshot).hexdigest()
        self.previous = pointer(1, snapshot_id)
        self.bucket[STABLE] = self.previous
        self.bucket[f"{PREFIX}/snapshots/{snapshot_id}/snapshot.json"] = snapshot
        self.bucket[f"{PREFIX}/roots/{root_id}"] = root + (b" " if tamper else b"")

    def test_unchanged_buckets_are_not_uploaded_again_and_children_go_first(self):
        # The unchanged bucket lists a shard this mirror does not have, so
        # publication fails unless it skips that bucket entirely.
        unchanged = compact([{"sha256": "f" * 64}])
        self.prepare(extra=[unchanged])
        new_bucket, old_bucket = (f"{PREFIX}/{key}" for key in self.bucket_keys)
        self.previous_root([old_bucket.rsplit("/", 1)[1]])
        self.bucket[old_bucket] = unchanged
        self.publish(self.previous)
        self.assertIn(old_bucket, self.public_reads)
        keys = [key for key, *_ in self.puts]
        self.assertIn(new_bucket, keys)
        self.assertNotIn(old_bucket, keys)
        kinds = [key.removeprefix(f"{PREFIX}/").split("/")[0] for key in keys]
        self.assertEqual(kinds, ["shards", "buckets", "roots", "snapshots", "snapshots", "stable.json"])
        self.assertEqual(self.bucket[STABLE], self.candidate)

    def test_an_unverifiable_previous_root_uploads_every_bucket(self):
        unchanged = compact([{"sha256": "f" * 64}])
        self.prepare(extra=[unchanged])
        old_bucket = self.bucket_keys[1].rsplit("/", 1)[1]
        self.previous_root([old_bucket], tamper=True)
        with self.assertRaises(FileNotFoundError):
            self.publish(self.previous)
        self.assertEqual(self.bucket[STABLE], self.previous)
        # It failed on the old bucket's shard, before any bucket or root.
        self.assertTrue(all("/shards/" in key for key, *_ in self.puts))

    def test_a_lost_or_altered_previous_bucket_uploads_every_bucket(self):
        unchanged = compact([{"sha256": "f" * 64}])
        for served in (None, unchanged + b" "):
            with self.subTest(served=served):
                self.setUp()
                self.prepare(extra=[unchanged])
                old_bucket = self.bucket_keys[1]
                self.previous_root([old_bucket.rsplit("/", 1)[1]])
                if served is not None:
                    self.bucket[f"{PREFIX}/{old_bucket}"] = served
                # Uploading the unchanged bucket's shard fails: the mirror lacks it.
                with self.assertRaises(FileNotFoundError):
                    self.publish(self.previous)
                self.assertEqual(self.bucket[STABLE], self.previous)

    def test_a_failed_previous_root_transfer_uploads_every_bucket(self):
        for failure in (TimeoutError("timed out"), ConnectionResetError("reset"),
                        http.client.IncompleteRead(b"partial"), http.client.RemoteDisconnected("closed")):
            with self.subTest(failure=failure), patch.object(r2, "_public", side_effect=failure), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(r2.published_buckets(PREFIX, self.previous), set())
            self.assertIn("Uploading every bucket", output.getvalue())

    def test_journal_pointer_requires_exact_canonical_bytes(self):
        self.assertEqual(r2.parse_pointer(self.previous), (1, "b" * 64))
        for invalid in (self.previous + b"\n", pointer(True, "b" * 64), b"[]", b" " * 257):
            with self.subTest(invalid=invalid):
                with self.assertRaises(ValueError):
                    r2.parse_pointer(invalid)


class RowsTest(unittest.TestCase):
    def test_cargo_paths_follow_the_actual_build(self):
        def artifact(kind, name, path):
            return {"reason": "compiler-artifact", "target": {"kind": [kind], "name": name},
                    "executable": path}

        cli = "/alternate path/triple/debug/mise-pkg"
        checker = "/alternate path/triple/debug/examples/check_platform"
        messages = [
            {"reason": "build-finished"},
            artifact("lib", "mise-pkg", None),
            artifact("bin", "mise-pkg", cli),
            artifact("example", "check_platform", checker),
        ]
        self.assertEqual(build.executable(messages, "bin", "mise-pkg"), Path(cli))
        self.assertEqual(build.executable(messages, "example", "check_platform"), Path(checker))
        for invalid in ([], messages + [artifact("bin", "mise-pkg", "/other")],
                        [artifact("bin", "mise-pkg", "/malformed\nVAR=value")]):
            with self.assertRaises(ValueError):
                build.executable(invalid, "bin", "mise-pkg")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.cli = Path("/bin/fixture")
        self.tools = {f"tool-{i}": compact([{"tool": f"tool-{i}", "n": i}]) for i in range(6)}
        self.base = self.review("base", self.tools)
        self.served = dict(self.objects)
        self.fetched = []

    def review(self, name, tools):
        """Write a review descriptor for a tree of `tools` and keep its objects."""
        buckets = [[] for _ in range(256)]
        objects = {}
        for tool, data in sorted(tools.items()):
            digest = hashlib.sha256(data).hexdigest()
            objects[f"rows/tools/{digest}.json"] = data
            buckets[hashlib.sha256(tool.encode()).digest()[0]].append({"tool": tool, "sha256": digest})
        digests = []
        for entries in buckets:
            data = compact(entries)
            digests.append(hashlib.sha256(data).hexdigest())
            objects[f"rows/buckets/{digests[-1]}.json"] = data
        root = compact({"format": "mise-pkg-approved-rows-v3", "buckets": digests})
        digest = hashlib.sha256(root).hexdigest()
        objects[f"rows/roots/{digest}.json"] = root
        self.objects = objects
        path = self.dir / name / "review.json"
        path.parent.mkdir()
        path.write_bytes(compact({"schema": "mise-pkg-approved-rows-v3", "sha256": digest,
                                  "rows_sha256": "0" * 64, "row_count": len(tools)}))
        return path

    def bundle(self, tools):
        review = self.review("bundle", tools)
        for key, data in self.objects.items():
            (review.parent / key).parent.mkdir(parents=True, exist_ok=True)
            (review.parent / key).write_bytes(data)
        return review.parent

    def public(self, key, limit):
        self.fetched.append(key)
        if key not in self.served:
            raise RuntimeError(f"public read of {key} returned HTTP 404")
        return self.served[key][:limit + 1]

    def changed(self):
        tools = dict(self.tools)
        tools["tool-1"] = compact([{"tool": "tool-1", "n": 100}])
        tools["tool-new"] = compact([{"tool": "tool-new"}])
        del tools["tool-2"]
        return tools

    def test_fetch_checks_every_digest_before_rust_verification(self):
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify") as verify:
            verify.return_value = b"verified"
            store = self.dir / "store"
            self.assertEqual(rows.approved(self.cli, self.base, store), b"verified")
            verify.assert_called_once_with(self.cli, self.base, store)
            self.assertEqual({str(p.relative_to(store)) for p in store.rglob("*.json")}, set(self.served))
            verify.reset_mock()
            key = next(k for k in self.served if k.startswith("rows/tools/"))
            self.served[key] = b"tampered"
            with self.assertRaisesRegex(ValueError, "does not match its digest"):
                rows.approved(self.cli, self.base)
            verify.assert_not_called()
            # A damaged stored object is fetched again rather than trusted.
            (store / key).write_bytes(b"damaged")
            with self.assertRaisesRegex(ValueError, "does not match its digest"):
                rows.approved(self.cli, self.base, store)
            verify.assert_not_called()

    def test_invalid_review_digests_never_reach_the_origin(self):
        for digest in ("../stable", "A" * 64, None):
            self.base.write_bytes(compact({"sha256": digest}))
            with patch.object(r2, "_public") as fetch, self.assertRaises(ValueError):
                rows.approved(self.cli, self.base)
            fetch.assert_not_called()
        with self.assertRaisesRegex(ValueError, "unknown review object kind"):
            r2.fetch_review_object("../v1", "a" * 64, 1)

    def test_fetch_requires_the_rust_verifier(self):
        reject = subprocess.CalledProcessError(1, "verify-rows")
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify", side_effect=reject):
            with self.assertRaises(subprocess.CalledProcessError):
                rows.approved(self.cli, self.base)

    def test_a_shared_store_downloads_only_objects_a_review_changes(self):
        head = self.bundle(self.changed())
        self.served.update(self.objects)
        store = self.dir / "store"
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify"):
            rows.approved(self.cli, self.base, store)
            self.fetched.clear()
            rows.approved(self.cli, head / "review.json", store)
        kinds = [key.split("/")[1] for key in self.fetched]
        self.assertEqual(kinds.count("roots"), 1)
        self.assertEqual(kinds.count("tools"), 2)
        self.assertLessEqual(kinds.count("buckets"), 3)

    def test_only_version_bumps_of_approved_tools_are_routine(self):
        def pin(version, system="x86_64-linux", **changes):
            flake = {"type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": version * 40}
            return {"tool": "jq", "attr": "jq", "output": "bin", "system": system, "version": version,
                    "store_path": f"/nix/store/{version}-{system}", "flake": flake, **changes}

        def best(row):
            return {"preferred": row}

        mac = pin("1", "aarch64-darwin")
        fork = {**pin("3")["flake"], "owner": "someone"}
        old = [mac, pin("1"), best(pin("2"))]
        kept = [mac, pin("1"), pin("2")]
        cases = {
            "one system": (kept + [best(pin("3"))], True),
            "both systems": (kept + [best(pin("3")), best(pin("3", "aarch64-darwin"))], True),
            "history dropped": ([mac, pin("2"), best(pin("3"))], False),
            "history rewritten": ([mac, pin("1", store_path="/nix/store/x"), pin("2"), best(pin("3"))], False),
            "duplicated pin": (kept + [pin("1"), best(pin("3"))], False),
            "older pin preferred": ([mac, best(pin("1")), pin("2")], False),
            "new pin not preferred": (old + [pin("3")], False),
            "two new pins": (kept + [pin("3"), best(pin("4"))], False),
            "rebuild of a version": (kept + [best(pin("2", store_path="/nix/store/x"))], False),
            "other attribute": (kept + [best(pin("3", attr="jq_2"))], False),
            "other output": (kept + [best(pin("3", output="out"))], False),
            "other flake": (kept + [best(pin("3", flake=fork))], False),
            "new system": (kept + [best(pin("3")), pin("3", "x86_64-darwin")], False),
            "system dropped": ([pin("1"), pin("2"), best(pin("3"))], False),
        }
        tools = {**self.tools, "jq": compact(old)}
        base = self.review("jq-base", tools)
        self.served = dict(self.objects)

        def routine(name, head):
            bundle = self.review(name, head).parent
            for key, data in self.objects.items():
                (bundle / key).parent.mkdir(parents=True, exist_ok=True)
                (bundle / key).write_bytes(data)
            with patch.object(r2, "_public", side_effect=self.public), contextlib.redirect_stderr(io.StringIO()):
                return rows.routine(base, bundle, self.dir / f"{name}-store")

        bumped = {**tools, "jq": compact(kept + [best(pin("3"))])}
        for name, (new, expected) in cases.items():
            with self.subTest(name):
                self.assertIs(routine(name, {**tools, "jq": compact(new)}), expected)
        self.assertFalse(routine("unchanged", tools))
        self.assertFalse(routine("added", {**bumped, "new": compact([pin("1", tool="new")])}))
        self.assertFalse(routine("removed", {k: v for k, v in bumped.items() if k != "tool-1"}))
        # Without the base rows every tool counts as added.
        self.served = {}
        self.assertFalse(routine("unreadable", bumped))

    def test_only_listed_new_tools_are_additions(self):
        def pin(tool, system="x86_64-linux", **changes):
            return {"tool": tool, "attr": tool, "output": "out", "system": system, "version": "1",
                    "store_path": f"/nix/store/{tool}-{system}", "flake": {}, **changes}

        def pair(tool, **changes):
            return compact([
                pin(tool, "aarch64-darwin", **changes),
                pin(tool, "aarch64-linux", **changes),
                pin(tool, **changes),
            ])

        base = self.review("base-add", self.tools)
        self.served = dict(self.objects)

        def additions(name, head, wanted=("new",)):
            bundle = self.review(name, head).parent
            for key, data in self.objects.items():
                (bundle / key).parent.mkdir(parents=True, exist_ok=True)
                (bundle / key).write_bytes(data)
            store = self.dir / f"{name}-store"
            with patch.object(r2, "_public", side_effect=self.public), contextlib.redirect_stderr(io.StringIO()):
                if name in ("one", "two"):
                    # What only adds tools is never a routine version update.
                    self.assertFalse(rows.routine(base, bundle, store))
                return rows.additions(base, bundle, store, list(wanted))

        some = next(iter(self.tools))
        self.assertTrue(additions("one", {**self.tools, "new": pair("new")}))
        self.assertTrue(additions("two", {**self.tools, "new": pair("new"), "more": pair("more")}, ("more", "new")))
        for name, head, wanted in (
            ("nothing", self.tools, ()),
            ("missing", {**self.tools, "new": pair("new")}, ("new", "more")),
            ("extra", {**self.tools, "new": pair("new"), "more": pair("more")}, ("new",)),
            ("changed", {**self.tools, "new": pair("new"), some: pair(some)}, ("new",)),
            ("listed change", {**self.tools, some: pair(some)}, (some,)),
            ("removed", {"new": pair("new"), **{k: v for k, v in self.tools.items() if k != some}}, ("new",)),
            ("listed removal", {k: v for k, v in self.tools.items() if k != some}, (some,)),
            ("one system", {**self.tools, "new": compact([pin("new")])}, ("new",)),
            ("two pins", {**self.tools, "new": compact([pin("new"), pin("new", version="2"), pin("new", "aarch64-darwin")])}, ("new",)),
            ("other attribute", {**self.tools, "new": pair("new", attr="other")}, ("new",)),
        ):
            with self.subTest(name):
                self.assertFalse(additions(name.replace(" ", "-"), head, wanted))
        self.served = {}
        self.assertFalse(additions("unreadable", {**self.tools, "new": pair("new")}))

    def test_stage_uploads_only_changed_objects_and_the_root_last(self):
        bundle = self.bundle(self.changed())
        uploads = []
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify") as verify, \
                patch.object(r2, "upload_review_object", side_effect=lambda *a: uploads.append(a)), \
                contextlib.redirect_stderr(io.StringIO()):
            verify.side_effect = subprocess.CalledProcessError(1, "verify-rows")
            with self.assertRaises(subprocess.CalledProcessError):
                rows.stage(self.cli, bundle, self.base)
            self.assertEqual(uploads, [])
            verify.side_effect = None
            rows.stage(self.cli, bundle, self.base)
        verify.assert_called_with(self.cli, bundle / "review.json", bundle)
        new = self.changed()
        expected_tools = {new["tool-1"], new["tool-new"]}
        tools = [data for kind, data in uploads if kind == "tools"]
        self.assertEqual(set(tools), expected_tools)
        changed_slots = {hashlib.sha256(t.encode()).digest()[0] for t in ("tool-1", "tool-2", "tool-new")}
        self.assertEqual(len([kind for kind, _ in uploads if kind == "buckets"]), len(changed_slots))
        self.assertEqual(uploads[-1][0], "roots")
        self.assertEqual([kind for kind, _ in uploads].count("roots"), 1)
        # Every upload is the bundle's bytes under the digest it names.
        for kind, data in uploads:
            key = f"rows/{kind}/{hashlib.sha256(data).hexdigest()}.json"
            self.assertEqual((bundle / key).read_bytes(), data)

    def test_stage_uploads_everything_without_a_readable_base(self):
        bundle = self.bundle(self.changed())
        missing = RuntimeError("public read returned HTTP 404")
        for failure in (missing, TimeoutError("timed out"), http.client.IncompleteRead(b"")):
            uploads = []
            with self.subTest(failure=failure), patch.object(r2, "_public", side_effect=failure), \
                    patch.object(rows, "verify"), \
                    patch.object(r2, "upload_review_object", side_effect=lambda *a: uploads.append(a)), \
                    contextlib.redirect_stderr(io.StringIO()) as messages:
                rows.stage(self.cli, bundle, self.base)
            self.assertIn("cannot read the base rows", messages.getvalue())
            self.assertEqual(len([k for k, _ in uploads if k == "tools"]), len(self.changed()))
            self.assertEqual(len([k for k, _ in uploads if k == "buckets"]), len(self.changed()) + 1)
            self.assertEqual(uploads[-1][0], "roots")

    def test_stage_uploads_everything_if_a_reused_base_bucket_is_unreadable(self):
        bundle = self.bundle(self.changed())
        slot = hashlib.sha256(b"tool-0").digest()[0]
        root = next(k for k in self.served if k.startswith("rows/roots/"))
        bucket = json.loads(self.served[root])["buckets"][slot]
        self.served.pop(f"rows/buckets/{bucket}.json")
        uploads = []
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify"), \
                patch.object(r2, "upload_review_object", side_effect=lambda *a: uploads.append(a)), \
                contextlib.redirect_stderr(io.StringIO()) as messages:
            rows.stage(self.cli, bundle, self.base)
        self.assertIn("cannot read the base rows", messages.getvalue())
        self.assertIn(("buckets", compact([{"tool": "tool-0", "sha256": digest_of(self.tools["tool-0"])}])), uploads)
        self.assertEqual(uploads[-1][0], "roots")

    def test_stage_uploads_everything_if_a_changed_base_bucket_is_unreadable(self):
        bundle = self.bundle(self.changed())
        slot = hashlib.sha256(b"tool-1").digest()[0]
        root = next(k for k in self.served if k.startswith("rows/roots/"))
        bucket = json.loads(self.served[root])["buckets"][slot]
        key = f"rows/buckets/{bucket}.json"
        for served in (None, b"altered"):
            uploads = []
            if served is None:
                self.served.pop(key, None)
            else:
                self.served[key] = served
            with self.subTest(served=served), patch.object(r2, "_public", side_effect=self.public), \
                    patch.object(rows, "verify"), \
                    patch.object(r2, "upload_review_object", side_effect=lambda *a: uploads.append(a)), \
                    contextlib.redirect_stderr(io.StringIO()) as messages:
                rows.stage(self.cli, bundle, self.base)
            self.assertIn("cannot read the base rows", messages.getvalue())
            self.assertEqual(len([k for k, _ in uploads if k == "tools"]), len(self.changed()))
            self.assertEqual(uploads[-1][0], "roots")

    def test_a_base_root_with_the_wrong_bucket_count_uploads_everything(self):
        bundle = self.bundle(self.changed())
        root = next(k for k in self.served if k.startswith("rows/roots/"))
        short = compact({"format": "mise-pkg-approved-rows-v3",
                         "buckets": json.loads(self.served[root])["buckets"][:255]})
        digest = hashlib.sha256(short).hexdigest()
        self.served[f"rows/roots/{digest}.json"] = short
        self.base.write_bytes(compact({"sha256": digest}))
        with patch.object(r2, "_public", side_effect=self.public), \
                contextlib.redirect_stderr(io.StringIO()) as messages:
            changed = rows.diff(self.base, bundle, self.dir / "store")
        self.assertIn("different number of buckets", messages.getvalue())
        self.assertEqual(sum(len(tools) for _, tools in changed), len(self.changed()))

    def test_stage_refuses_bundle_objects_altered_after_verification(self):
        bundle = self.bundle(self.changed())
        tool = self.changed()["tool-new"]
        (bundle / f"rows/tools/{hashlib.sha256(tool).hexdigest()}.json").write_bytes(b"altered")
        with patch.object(r2, "_public", side_effect=self.public), patch.object(rows, "verify"), \
                patch.object(r2, "upload_review_object") as upload, self.assertRaisesRegex(ValueError, "altered"):
            rows.stage(self.cli, bundle, self.base)
        upload.assert_not_called()

    def test_changes_link_each_changed_tool_before_and_after(self):
        new = self.changed()
        new["a|`*_tool"] = compact([{"tool": "x"}])
        bundle = self.bundle(new)
        with patch.object(r2, "_public", side_effect=self.public):
            text = rows.describe(rows.diff(self.base, bundle, self.dir / "store"))
        digest = {tool: hashlib.sha256(data).hexdigest() for tool, data in {**self.tools, **new}.items()}
        lines = text.splitlines()
        self.assertTrue(lines[0].startswith("**4 changed tools.**"))
        link = "[rows](https://nix.jdx.dev/rows/tools/{}.json)".format
        self.assertIn(f"| tool-1 | {link(digest_of(self.tools['tool-1']))} | "
                      f"{link(digest['tool-1'])} |", lines)
        self.assertIn(f"| tool-2 | {link(digest['tool-2'])} | — |", lines)
        self.assertIn(f"| tool-new | — | {link(digest['tool-new'])} |", lines)
        self.assertIn(f"| a\\|\\`\\*\\_tool | — | {link(digest['a|`*_tool'])} |", lines)
        self.assertNotIn("tool-0", text)
        with patch.object(rows, "LISTED", 1):
            self.assertIn("…and 3 more", rows.describe(rows.diff(self.base, bundle, self.dir / "store")))
        self.assertEqual(rows.describe([]), "No tools changed.\n")

    def unstaged(self):
        """A review whose root R2 lacks, with its rows published as one array."""
        array = compact([{"tool": t} for t in sorted(self.tools)])
        digest = hashlib.sha256(array).hexdigest()
        review = json.loads(self.base.read_bytes())
        review["rows_sha256"] = digest
        self.base.write_bytes(compact(review))
        tree = dict(self.objects)
        self.served = {f"rows/{digest}.json": array}

        def rebuild(cli, dest, rows_path):
            self.assertEqual((cli, rows_path.read_bytes()), (self.cli, array))
            for key, data in tree.items():
                (dest / key).parent.mkdir(parents=True, exist_ok=True)
                (dest / key).write_bytes(data)
            (dest / "review.json").write_bytes(self.base.read_bytes())
        return rebuild, tree

    def public_404(self, key, limit):
        self.fetched.append(key)
        if key not in self.served:
            raise r2.Missing(f"public read of {key} returned HTTP 404")
        return self.served[key][:limit + 1]

    def test_an_unstaged_root_is_rebuilt_from_the_published_rows(self):
        rebuild, _ = self.unstaged()

        def check(cli, review, tree):
            self.assertEqual((cli, review), (self.cli, self.base))
            self.assertEqual((tree / "review.json").read_bytes(), self.base.read_bytes())
            return b"verified"

        with patch.object(r2, "_public", side_effect=self.public_404), \
                patch.object(rows, "verify", side_effect=check) as verify, \
                patch.object(rows, "bundle", side_effect=rebuild) as build, \
                contextlib.redirect_stderr(io.StringIO()) as messages:
            self.assertEqual(rows.approved(self.cli, self.base), b"verified")
        self.assertIn("not staged", messages.getvalue())
        build.assert_called_once()
        verify.assert_called_once()

    def test_a_rebuilt_tree_must_reproduce_the_review_exactly(self):
        rebuild, _ = self.unstaged()

        def different(cli, dest, rows_path):
            rebuild(cli, dest, rows_path)
            (dest / "review.json").write_bytes(self.base.read_bytes() + b"\n")

        with patch.object(r2, "_public", side_effect=self.public_404), patch.object(rows, "verify") as verify, \
                patch.object(rows, "bundle", side_effect=different), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(ValueError, "do not rebuild the reviewed tree"):
                rows.approved(self.cli, self.base)
        verify.assert_not_called()

    def test_published_rows_must_match_the_reviewed_array_digest(self):
        rebuild, _ = self.unstaged()
        key = next(iter(self.served))
        self.served[key] = b"[]"
        with patch.object(r2, "_public", side_effect=self.public_404), patch.object(rows, "verify") as verify, \
                patch.object(rows, "bundle", side_effect=rebuild) as build, contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(ValueError, "reviewed array digest"):
                rows.approved(self.cli, self.base)
        build.assert_not_called()
        verify.assert_not_called()

    def test_only_an_absent_root_rebuilds_the_tree(self):
        # A served root with a missing child, or a root that fails for any
        # other reason, fails closed.
        bucket = next(k for k in self.served if k.startswith("rows/buckets/"))
        del self.served[bucket]
        with patch.object(r2, "_public", side_effect=self.public_404), patch.object(rows, "verify") as verify, \
                patch.object(rows, "bundle") as build:
            with self.assertRaises(r2.Missing):
                rows.approved(self.cli, self.base)
            for failure in (RuntimeError("HTTP 500"), TimeoutError("timed out")):
                with patch.object(r2, "_public", side_effect=failure), self.assertRaises(type(failure)):
                    rows.approved(self.cli, self.base)
        build.assert_not_called()
        verify.assert_not_called()

    def test_ensure_stages_an_absent_root_once_and_root_last(self):
        rebuild, tree = self.unstaged()
        uploads = []

        def upload(kind, data):
            uploads.append(kind)
            self.served[f"rows/{kind}/{hashlib.sha256(data).hexdigest()}.json"] = data

        with patch.object(r2, "_public", side_effect=self.public_404), patch.object(rows, "verify"), \
                patch.object(rows, "bundle", side_effect=rebuild), \
                patch.object(r2, "upload_review_object", side_effect=upload), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertFalse(rows.staged(self.base))
            rows.ensure(self.cli, self.base)
            self.assertTrue(rows.staged(self.base))
            self.assertEqual(len(uploads), len({k for k in tree if not k.startswith("rows/buckets/")}) +
                             len({k for k in tree if k.startswith("rows/buckets/")}))
            self.assertEqual(uploads[-1], "roots")
            uploads.clear()
            rows.ensure(self.cli, self.base)
        self.assertEqual(uploads, [])
        with patch.object(r2, "_public", side_effect=RuntimeError("HTTP 500")), self.assertRaises(RuntimeError):
            rows.staged(self.base)

    def test_only_http_404_means_an_object_is_missing(self):
        for status in (404, 403, 500):
            connection = MagicMock()
            connection.getresponse.return_value.__enter__.return_value.status = status
            with self.subTest(status=status), patch.object(r2, "HTTPSConnection", return_value=connection), \
                    self.assertRaises(RuntimeError) as raised:
                r2._public("rows/roots/x.json", 1)
            self.assertEqual(isinstance(raised.exception, r2.Missing), status == 404)

    def test_review_uploads_are_immutable_and_confirmed(self):
        data = b"[]"
        key = f"rows/buckets/{hashlib.sha256(data).hexdigest()}.json"
        with patch.object(r2, "_R2") as client, patch.object(r2, "_verify_public") as confirm:
            r2.upload_review_object("buckets", data)
            client.return_value.put.assert_called_once_with(key, data)
            confirm.assert_called_once_with(key, data)
            for kind, invalid in (("buckets", b""), ("buckets", b" " * (r2.TOOL_LIMIT + 1)), ("../v1", data)):
                with self.assertRaises(ValueError):
                    r2.upload_review_object(kind, invalid)


def digest_of(data):
    return hashlib.sha256(data).hexdigest()
