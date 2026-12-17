"""Exercise official release locations and bounded historical lookup."""

import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

from catalog.discovery import release_locations as lookup


CURRENT = "a" * 40
OLDER = "b" * 40
LATEST = f"nixpkgs-27.05pre100.{CURRENT[:12]}"
PREVIOUS = f"nixpkgs-27.05pre80.{OLDER[:12]}"


def listing(name, *, prefix="nixpkgs/nixpkgs-27.05pre"):
    return f"""<ListBucketResult xmlns="{lookup.S3['s3']}">
      <Name>nix-releases</Name>
      <Prefix>{prefix}</Prefix>
      <IsTruncated>true</IsTruncated>
      <NextContinuationToken>a+/b=</NextContinuationToken>
      <CommonPrefixes><Prefix>{name}</Prefix></CommonPrefixes>
    </ListBucketResult>""".encode()


class ReleaseLocations(unittest.TestCase):
    def test_checks_current_redirect(self):
        with patch.object(lookup, "request", return_value=lookup.BASE + LATEST) as get:
            self.assertEqual(lookup.current_release(), LATEST)
        get.assert_called_once_with(lookup.CHANNEL, "/nixpkgs-unstable", status=302, limit=0)
        for target in (f"https://example.com/nixpkgs/{LATEST}", f"{lookup.BASE}{LATEST}?different"):
            with patch.object(lookup, "request", return_value=target):
                with self.assertRaisesRegex(ValueError, "invalid current"):
                    lookup.current_release()

    def test_archive_page_checks_scope_and_quotes_cursor(self):
        with patch.object(lookup, "request", return_value=listing(f"nixpkgs/{PREVIOUS}/")) as get:
            self.assertEqual(lookup.archive_page("27.05", "a+/b="), ([PREVIOUS], "a+/b="))
        host, target = get.call_args.args
        self.assertEqual(host, lookup.ARCHIVE)
        self.assertEqual(parse_qs(urlsplit(target).query)["continuation-token"], ["a+/b="])
        with patch.object(lookup, "request", return_value=listing("nixpkgs/../other/")):
            with self.assertRaisesRegex(ValueError, "invalid nixpkgs release"):
                lookup.archive_page("27.05", None)
        with patch.object(lookup, "request", return_value=listing(f"nixpkgs/{PREVIOUS}/", prefix="wrong")):
            with self.assertRaisesRegex(ValueError, "release series"):
                lookup.archive_page("27.05", None)

    def resolve(self, *, page_budget, pages, historical_revision=OLDER):
        with patch.object(lookup, "current_release", return_value=LATEST), patch.object(
            lookup, "archive_page", side_effect=pages
        ) as archive, patch.object(lookup, "revision_at", side_effect=[CURRENT, historical_revision]) as revision:
            result = lookup.resolve({CURRENT, OLDER}, [], page_budget)
        return result, archive, revision

    def test_resolves_full_revisions_across_pages(self):
        result, archive, revision = self.resolve(page_budget=2, pages=[([], "continue"), ([PREVIOUS], None)])
        self.assertEqual(result["located"], {CURRENT: LATEST, OLDER: PREVIOUS})
        self.assertEqual(result["unresolved"], [])
        self.assertEqual([call.args for call in archive.call_args_list], [("27.05", None), ("27.05", "continue")])
        self.assertEqual([call.args for call in revision.call_args_list], [(LATEST,), (PREVIOUS,)])

    def test_distinguishes_exhausted_budget_from_an_unmatched_revision(self):
        partial, archive, revision = self.resolve(page_budget=1, pages=[([], "continue")])
        self.assertEqual(partial["incomplete_series"], ["27.05"])
        self.assertEqual(partial["unresolved"], [OLDER])
        self.assertEqual(archive.call_count, 1)
        self.assertEqual(revision.call_count, 1)
        collision = OLDER[:12] + "c" * 28
        complete, _, _ = self.resolve(page_budget=1, pages=[([PREVIOUS], None)], historical_revision=collision)
        self.assertEqual(complete["incomplete_series"], [])
        self.assertEqual(complete["unresolved"], [OLDER])
        self.assertEqual(complete["located"], {CURRENT: LATEST})

    def test_refuses_a_repeated_archive_cursor(self):
        with self.assertRaisesRegex(ValueError, "archive cursor repeated"):
            self.resolve(page_budget=3, pages=[([], "same"), ([], "same"), ([PREVIOUS], None)])


if __name__ == "__main__":
    unittest.main()
