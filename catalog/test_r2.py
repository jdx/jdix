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
from unittest.mock import Mock, patch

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
        self.bundle = Path(tmp.name)
        self.review = self.bundle / "review.json"
        self.data = b'[{"tool":"jq"}]'
        self.digest = hashlib.sha256(self.data).hexdigest()
        self.review.write_bytes(compact({"sha256": self.digest}))
        self.key = f"rows/{self.digest}.json"
        self.cli = Path("/bin/fixture")

    def test_public_rows_must_match_before_verification(self):
        with patch.object(rows, "REVIEW", self.review), patch.object(
            r2, "_public", return_value=b"wrong"
        ) as fetch, patch.object(rows, "verify") as verify:
            with self.assertRaisesRegex(ValueError, "reviewed digest"):
                rows.approved(self.cli)
            fetch.assert_called_once_with(self.key, r2.LIMIT)
            verify.assert_not_called()
            fetch.reset_mock()
            self.review.write_bytes(compact({"sha256": "../stable"}))
            with self.assertRaises(ValueError):
                rows.approved(self.cli)
            fetch.assert_not_called()

    def test_fetch_requires_the_rust_verifier(self):
        def reject(cli, descriptor, path):
            self.assertEqual((cli, descriptor), (self.cli, self.review))
            self.assertEqual(path.read_bytes(), self.data)
            raise subprocess.CalledProcessError(1, "verify-rows")

        with patch.object(rows, "REVIEW", self.review), patch.object(
            r2, "_public", return_value=self.data
        ), patch.object(rows, "verify", side_effect=reject):
            with self.assertRaises(subprocess.CalledProcessError):
                rows.approved(self.cli)

    def test_stage_only_writes_verified_object_and_confirms_public_bytes(self):
        with patch.object(rows, "verify") as verify, patch.object(
            r2, "_R2"
        ) as client, patch.object(r2, "_verify_public") as confirm:
            verify.return_value = b"changed"
            with self.assertRaisesRegex(ValueError, "unexpected digest"):
                rows.stage(self.cli, self.bundle)
            client.assert_not_called()
            verify.return_value = self.data
            rows.stage(self.cli, self.bundle)
            verify.assert_called_with(self.cli, self.review, self.bundle / self.key)
            client.return_value.put.assert_called_once_with(self.key, self.data)
            confirm.assert_called_once_with(self.key, self.data)
