"""Locate immutable nixpkgs releases for pinned revisions."""

import argparse
from contextlib import closing
import http.client
import json
import re
from urllib.parse import urlencode
from xml.etree import ElementTree

from catalog.discovery.discover import require
from catalog.discovery.release import BASE, RELEASE, release_revision


CHANNEL = "channels.nixos.org"
RELEASES = "releases.nixos.org"
ARCHIVE = "nix-releases.s3.amazonaws.com"
S3 = {"s3": "http://s3.amazonaws.com/doc/2006-03-01/"}
SERIES = re.compile(r"[0-9]+\.[0-9]+")
REVISION = re.compile(r"[a-f0-9]{40}")
MAX_PAGES = 8
MAX_REVISIONS = 100
MAX_PAGE_BYTES = 128 << 10


def request(host, target, *, status=200, limit):
    with closing(http.client.HTTPSConnection(host, timeout=20)) as connection:
        connection.request("GET", target, headers={"User-Agent": "mise-pkg-catalog-discovery"})
        with connection.getresponse() as response:
            require(response.status == status, f"unexpected {host} response: {response.status}")
            if status == 302:
                return response.getheader("Location")
            expected = response.length
            require(expected is None or expected <= limit, f"oversized {host} response")
            raw = response.read(limit + 1)
            require(len(raw) <= limit, f"oversized {host} response")
            require(expected is None or len(raw) == expected, f"incomplete {host} response")
            return raw


def current_release():
    url = request(CHANNEL, "/nixpkgs-unstable", status=302, limit=0)
    require(isinstance(url, str), "missing current nixpkgs release")
    name = url.removeprefix(BASE)
    require(url == BASE + name and RELEASE.fullmatch(name), "invalid current nixpkgs release")
    return name


def revision_at(name):
    return release_revision(request(RELEASES, f"/nixpkgs/{name}/git-revision", limit=40), name)


def archive_page(series, token):
    prefix = f"nixpkgs/nixpkgs-{series}pre"
    query = {"list-type": 2, "prefix": prefix, "delimiter": "/", "max-keys": 100}
    if token is not None:
        query["continuation-token"] = token
    page = ElementTree.fromstring(request(ARCHIVE, f"/?{urlencode(query)}", limit=MAX_PAGE_BYTES))
    require(
        page.tag == f"{{{S3['s3']}}}ListBucketResult"
        and page.findtext("s3:Name", namespaces=S3) == "nix-releases"
        and page.findtext("s3:Prefix", namespaces=S3) == prefix,
        "archive listing does not match the requested release series",
    )
    names = []
    for entry in page.findall("s3:CommonPrefixes/s3:Prefix", S3):
        path = entry.text or ""
        name = path.removeprefix("nixpkgs/").removesuffix("/")
        require(path == f"nixpkgs/{name}/" and path.startswith(prefix) and RELEASE.fullmatch(name),
                "invalid nixpkgs release name in archive listing")
        names.append(name)
    status = page.findtext("s3:IsTruncated", namespaces=S3)
    require(status in {"true", "false"}, "missing archive pagination state")
    next_token = page.findtext("s3:NextContinuationToken", namespaces=S3)
    require(
        (status == "true" and next_token and len(next_token) <= 1024)
        or (status == "false" and next_token is None),
        "invalid archive continuation token",
    )
    return names, next_token


def resolve(revisions, series, page_budget):
    require(len(revisions) <= MAX_REVISIONS and all(REVISION.fullmatch(rev) for rev in revisions),
            f"expected up to {MAX_REVISIONS} full nixpkgs revisions")
    require(all(SERIES.fullmatch(item) for item in series), "invalid nixpkgs release series")
    require(0 <= page_budget <= MAX_PAGES, f"expected at most {MAX_PAGES} archive pages")
    current = current_release()
    current_revision = revision_at(current)
    locations = {current_revision: current} if current_revision in revisions else {}
    pending = set(revisions) - locations.keys()
    groups = list(dict.fromkeys(series)) or [current.removeprefix("nixpkgs-").split("pre", 1)[0]]
    partial = []
    revision_budget = MAX_REVISIONS
    for group in groups:
        if not pending:
            break
        token, seen = None, set()
        while page_budget and revision_budget:
            names, after = archive_page(group, token)
            page_budget -= 1
            prefixes = {rev[:12] for rev in pending}
            for name in names:
                if name.rsplit(".", 1)[-1] not in prefixes:
                    continue
                revision = revision_at(name)
                revision_budget -= 1
                if revision in pending:
                    locations[revision] = name
                    pending.remove(revision)
                if not pending:
                    break
                if not revision_budget:
                    partial.append(group)
                    break
            if not pending or not revision_budget or after is None:
                break
            require(after not in seen, "archive cursor repeated")
            seen.add(after)
            token = after
        else:
            partial.append(group)
    return dict(current=current, current_revision=current_revision, located=locations,
                unresolved=sorted(pending), incomplete_series=partial)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("revision", nargs="*")
    parser.add_argument("--series", action="append", default=[])
    parser.add_argument("--pages", type=int, default=MAX_PAGES)
    args = parser.parse_args()
    try:
        result = resolve(set(args.revision), args.series, args.pages)
    except (ElementTree.ParseError, OSError, http.client.HTTPException, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
