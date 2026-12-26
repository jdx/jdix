//! Inputs that cannot be had, and evaluation that does or does not need them.
use super::{FetchedSources, MemoryCache, REV, Request, digest, flake_tarball, github, sri};
use crate::BuildError;
use crate::sources::fetch::{Accept, MAX_NAR_BYTES, SourceCache};
use base64::prelude::*;
use jdix_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, Read};

const GONE: &str = "https://gitlab.com/api/v4/projects/demo%2Fgone/repository/archive.tar.gz?sha=0123456789abcdef0123456789abcdef01234567";
const DECLARED: &str = r#"url = "gitlab:demo/gone";"#;
const GONE_FLAKE: &[u8] = br#"{ outputs = { self }: { name = "gone"; }; }"#;
const LIB_FLAKE: &[u8] = br#"{ outputs = { self }: { name = "lib"; }; }"#;

fn flake_hash(flake: &[u8]) -> String {
    nar_hash(&nar_from_files([("flake.nix", flake, false)]).unwrap())
}

fn gone_node() -> Value {
    json!({
        "locked": {
            "type": "gitlab", "owner": "demo", "repo": "gone", "rev": REV,
            "narHash": flake_hash(GONE_FLAKE),
        },
        "original": {"type": "gitlab", "owner": "demo", "repo": "gone"},
    })
}

// The root's inputs are "lib", served from GitHub, and "gone".
fn lock_with(gone: Value) -> String {
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"lib": "lib", "gone": "gone"}},
        "lib": github(&flake_hash(LIB_FLAKE), json!({})),
        "gone": gone,
    }})
    .to_string()
}

type Response = io::Result<Box<dyn Read>>;

fn serve(gone: impl Fn() -> Response) -> impl Fn(&Request<'_>) -> Response {
    move |request| {
        if request.url.starts_with("https://github.com/demo/lib/") {
            Ok(Box::new(io::Cursor::new(flake_tarball(LIB_FLAKE))))
        } else {
            gone()
        }
    }
}

fn refused() -> Response {
    Err(io::Error::new(io::ErrorKind::TimedOut, "host is blocked"))
}

fn evaluate(inputs: &FetchedSources, gone: &str, name: &str) -> Result<String, BuildError> {
    let flake = format!(
        r#"{{
          inputs.lib.url = "github:demo/lib";
          inputs.gone = {{ {gone} }};
          outputs = inputs: {{
            packages.x86_64-linux.default = derivation {{
              name = {name}; system = "x86_64-linux"; builder = "/never";
            }};
          }};
        }}"#
    );
    let root = nar_from_files([
        ("flake.lock", inputs.lock().as_bytes(), false),
        ("flake.nix", flake.as_bytes(), false),
    ])
    .unwrap();
    inputs
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .map(|closure| closure.drv_path)
}

#[test]
fn a_failed_transfer_matters_only_to_evaluation_that_needs_it() {
    let lock = lock_with(gone_node());
    let cache = MemoryCache::default();
    let send = serve(refused);
    let err = FetchedSources::fetch_with(&lock, digest(&lock), &MemoryCache::default(), &send)
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Fetch { url, .. } if url == GONE),
        "{err}"
    );

    let partial = FetchedSources::fetch_available(&lock, digest(&lock), &cache, &send).unwrap();
    assert_eq!(partial.unavailable().keys().collect::<Vec<_>>(), ["gone"]);
    assert_eq!(cache.0.borrow().len(), 1);
    let complete = FetchedSources::fetch_available(
        &lock,
        digest(&lock),
        &MemoryCache::default(),
        serve(|| Ok(Box::new(io::Cursor::new(flake_tarball(GONE_FLAKE))))),
    )
    .unwrap();
    assert!(complete.unavailable().is_empty());
    let unused = "inputs.lib.name + builtins.head (builtins.attrNames inputs)";
    assert_eq!(
        evaluate(&partial, DECLARED, unused).unwrap(),
        evaluate(&complete, DECLARED, unused).unwrap()
    );

    evaluate(&complete, DECLARED, "inputs.gone.name").unwrap();
    for needed in [
        "inputs.gone.name",
        r#"if (builtins.tryEval inputs.gone.name).success then "a" else "b""#,
    ] {
        let err = evaluate(&partial, DECLARED, needed)
            .unwrap_err()
            .to_string();
        for part in ["\"gone\"", GONE, "host is blocked"] {
            assert!(err.contains(part), "{err}");
        }
    }
    let err = partial.source("gone").err().unwrap().to_string();
    assert!(err.contains("host is blocked"), "{err}");
}

#[test]
fn an_input_unavailable_once_is_still_verified_before_use() {
    let lock = lock_with(gone_node());
    let cache = MemoryCache::default();
    let fetch = |gone: fn() -> Response| {
        FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(gone))
    };
    assert_eq!(fetch(refused).unwrap().unavailable().len(), 1);
    // Bytes that do not match fail the set, even if nothing would read them.
    for bad in [
        (|| Ok(Box::new(io::Cursor::new(flake_tarball(b"{ outputs = _: { }; }"))) as _))
            as fn() -> Response,
        || Ok(Box::new(io::Cursor::new(b"\x1f\x8b not gzip".to_vec()))),
    ] {
        let err = fetch(bad).err().unwrap();
        assert!(matches!(err, BuildError::Invalid(_)), "{err}");
    }
    let hash = flake_hash(GONE_FLAKE);
    assert!(!cache.0.borrow().contains_key(&hash));

    let good = fetch(|| Ok(Box::new(io::Cursor::new(flake_tarball(GONE_FLAKE))))).unwrap();
    assert!(good.unavailable().is_empty());
    // A changed cache entry is an error too, not an unavailable input.
    let last = cache.0.borrow()[&hash].len() - 40;
    cache.0.borrow_mut().get_mut(&hash).unwrap()[last] ^= 1;
    let err = fetch(refused).err().unwrap().to_string();
    assert!(
        err.contains("host is blocked") && err.contains("the cached copy is damaged"),
        "{err}"
    );
}

#[test]
fn unsupported_and_oversized_inputs_are_unavailable() {
    let hash = flake_hash(GONE_FLAKE);
    let git = |url: &str| {
        json!({
            "locked": {
                "type": "git", "url": url, "rev": REV, "narHash": hash,
                "lastModified": 1, "revCount": 1,
            },
            "original": {"type": "git", "url": url},
        })
    };
    let zip: fn() -> Response = || Ok(Box::new(b"PK\x03\x04".as_slice()));
    let endless: fn() -> Response = || Ok(Box::new(io::repeat(0)));
    let url = "https://github.com/demo/repo/raw/abcdef1/list.json";
    let file = json!({
        "flake": false,
        "locked": {"type": "file", "url": url, "narHash": hash},
        "original": {"type": "file", "url": url},
    });
    for (node, declared, gone, reason) in [
        (
            git("ssh://git@gone.example/repo"),
            r#"url = "git+ssh://git@gone.example/repo";"#,
            refused as fn() -> Response,
            "unsupported locked source",
        ),
        (gone_node(), DECLARED, zip, "unsupported"),
        (
            file,
            r#"url = "file+https://github.com/demo/repo/raw/abcdef1/list.json"; flake = false;"#,
            endless,
            "budget",
        ),
    ] {
        let lock = lock_with(node);
        let cache = MemoryCache::default();
        let send = serve(gone);
        assert!(FetchedSources::fetch_with(&lock, digest(&lock), &cache, &send).is_err());
        let cache = MemoryCache::default();
        let inputs = FetchedSources::fetch_available(&lock, digest(&lock), &cache, &send).unwrap();
        let found = &inputs.unavailable()["gone"];
        assert!(found.contains(reason), "{found}");
        evaluate(&inputs, declared, "inputs.lib.name").unwrap();
        let err = evaluate(&inputs, declared, "inputs.gone.name").unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn only_an_unusable_response_has_a_warning() {
    let page: fn() -> Response = || Ok(Box::new(b"<html>\x1b[2J</html>".as_slice()));
    let empty: fn() -> Response = || Ok(Box::new(io::empty()));
    // A header that claims more than an input may unpack to.
    let large: fn() -> Response = || {
        let mut header = tar::Header::new_ustar();
        header.set_path("top/large").unwrap();
        header.set_mode(0o644);
        header.set_size(2 << 30);
        header.set_cksum();
        Ok(Box::new(io::Cursor::new(header.as_bytes().to_vec())))
    };
    let good: fn() -> Response = || Ok(Box::new(io::Cursor::new(flake_tarball(GONE_FLAKE))));
    let lock = lock_with(gone_node());
    let fetch = |gone: fn() -> Response| {
        let cache = MemoryCache::default();
        let inputs = FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(gone));
        (inputs, cache.0.borrow().len())
    };
    let over_limit = format!(
        "source archive content exceeds size limit (limits: {} and 1,000,000 entries for one input, \
         {} GiB and 2,000,000 entries for all inputs)",
        if LargeSource::MAX_NAR == 1 << 30 {
            "1 GiB"
        } else {
            "512 MiB"
        },
        MAX_NAR_BYTES >> 30,
    );
    for (gone, reason) in [
        (page, "unsupported source archive format"),
        (empty, "unsupported source archive format"),
        (large, over_limit.as_str()),
    ] {
        let (inputs, stored) = fetch(gone);
        let inputs = inputs.unwrap();
        let expected = format!("skipped flake input 'gone', which was not needed: {reason}");
        assert_eq!(inputs.warnings(), [("gone", expected)].into());
        assert_eq!(stored, 1);
    }
    let (inputs, _) = fetch(refused);
    let inputs = inputs.unwrap();
    assert_eq!(inputs.unavailable().len(), 1);
    assert!(inputs.warnings().is_empty());
    let (inputs, stored) = fetch(good);
    assert!(inputs.unwrap().warnings().is_empty());
    assert_eq!(stored, 2);
}

#[test]
fn a_lock_that_is_wrong_is_not_an_unavailable_input() {
    let cache = MemoryCache::default();
    let never = |_: &Request<'_>| -> Response { panic!("unexpected request") };
    let mut malformed = gone_node();
    malformed["locked"]["narHash"] = json!("sha256-short");
    let mut unpinned = gone_node();
    unpinned["locked"].as_object_mut().unwrap().remove("rev");
    for node in [malformed, unpinned] {
        let lock = lock_with(node);
        let err = FetchedSources::fetch_available(&lock, digest(&lock), &cache, never)
            .err()
            .unwrap();
        assert!(matches!(err, BuildError::Invalid(_)), "{err}");
    }
    let lock = lock_with(gone_node());
    let err = FetchedSources::fetch_available(&lock, [0; 32], &cache, never)
        .err()
        .unwrap();
    assert!(err.to_string().contains("digest mismatch"), "{err}");
}

#[test]
fn oversized_inputs_spend_the_aggregate_budget() {
    // A header alone claims more than one input may unpack to.
    let mut header = tar::Header::new_ustar();
    header.set_path("top/large").unwrap();
    header.set_mode(0o644);
    header.set_size(2 << 30);
    header.set_cksum();
    let large = header.as_bytes().to_vec();
    // How many inputs of the largest size fit, which depends on the platform.
    let room = MAX_NAR_BYTES / LargeSource::MAX_NAR;
    for (count, fits) in [(room - 1, true), (room, false)] {
        // Downloads run in URL order, so "lib" from GitHub comes last.
        let mut nodes = json!({
            "root": {"inputs": {"lib": "lib"}},
            "lib": github(&flake_hash(LIB_FLAKE), json!({})),
        });
        for index in 0..count {
            let label = format!("large{index}");
            let url = format!("https://a.example/{index}.tar");
            nodes["root"]["inputs"][&label] = json!(label);
            nodes[&label] = json!({
                "flake": false,
                "locked": {"type": "tarball", "url": url, "narHash": sri(label.as_bytes())},
                "original": {"type": "tarball", "url": url},
            });
        }
        let lock = json!({"version": 7, "root": "root", "nodes": nodes}).to_string();
        let inputs = FetchedSources::fetch_available(
            &lock,
            digest(&lock),
            &MemoryCache::default(),
            serve(|| Ok(Box::new(io::Cursor::new(large.clone())))),
        )
        .unwrap();
        let found = inputs.unavailable();
        assert_eq!(
            found.len(),
            if fits { count } else { count + 1 },
            "{found:?}"
        );
        assert_eq!(found.contains_key("lib"), !fits);
        assert!(found["large0"].contains("exceeds size limit"), "{found:?}");
    }
}

#[test]
fn a_source_that_evaluation_does_not_support_is_never_requested() {
    let url = "https://gone.example/repo.tar.gz?token=1";
    let tarball = json!({
        "locked": {"type": "tarball", "url": url, "narHash": flake_hash(GONE_FLAKE)},
        "original": {"type": "tarball", "url": url},
    });
    let mut forge = github(&flake_hash(GONE_FLAKE), json!({}));
    forge["locked"]["host"] = json!("github.example.com");
    let tarball_declared = format!("url = {url:?};");
    for (node, declared) in [
        (tarball, tarball_declared.as_str()),
        (forge, r#"url = "github:demo/lib?host=github.example.com";"#),
    ] {
        let lock = lock_with(node);
        let requested = || -> Response { panic!("request for an unsupported source") };
        let cache = MemoryCache::default();
        let inputs =
            FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(requested))
                .unwrap();
        let reason = &inputs.unavailable()["gone"];
        assert!(reason.contains("unsupported locked source"), "{reason}");
        evaluate(&inputs, declared, "inputs.lib.name").unwrap();
        let err = evaluate(&inputs, declared, "inputs.gone.name").unwrap_err();
        assert!(err.to_string().contains("unavailable"), "{err}");
    }
}

#[test]
fn a_node_without_a_hash_is_never_requested() {
    let git = json!({
        "locked": {"type": "git", "url": "https://gone.example/repo", "rev": REV},
        "original": {"type": "git", "url": "https://gone.example/repo"},
    });
    let mut forge = gone_node();
    forge["locked"].as_object_mut().unwrap().remove("narHash");
    let declared_git = r#"url = "git+https://gone.example/repo";"#;
    for (node, declared) in [(forge, DECLARED), (git, declared_git)] {
        let lock = lock_with(node);
        let requested = || -> Response { panic!("request for a node without a narHash") };
        let cache = MemoryCache::default();
        let err = FetchedSources::fetch_with(&lock, digest(&lock), &cache, serve(requested))
            .err()
            .unwrap();
        assert!(matches!(err, BuildError::Invalid(_)), "{err}");

        let inputs =
            FetchedSources::fetch_available(&lock, digest(&lock), &cache, serve(requested))
                .unwrap();
        assert_eq!(cache.0.borrow().len(), 1);
        evaluate(&inputs, declared, "inputs.lib.name").unwrap();
        for needed in ["inputs.gone.name", r#""${inputs.gone}""#] {
            let err = evaluate(&inputs, declared, needed).unwrap_err().to_string();
            assert!(err.contains("\"gone\"") && err.contains("narHash"), "{err}");
        }
    }
}

// A lock whose "gone" input is a plain file.
fn gone_file(hash: &str) -> (String, &'static str) {
    let url = "https://github.com/demo/repo/raw/abcdef1/list.json";
    let node = json!({
        "flake": false,
        "locked": {"type": "file", "url": url, "narHash": hash},
        "original": {"type": "file", "url": url},
    });
    (
        lock_with(node),
        r#"url = "file+https://github.com/demo/repo/raw/abcdef1/list.json"; flake = false;"#,
    )
}

fn over_limit(err: Option<BuildError>) -> String {
    match err {
        Some(BuildError::Invalid(reason)) => reason,
        Some(err) => panic!("not a limit: {err}"),
        None => panic!("the limit was ignored"),
    }
}

#[test]
fn a_file_that_only_its_archive_takes_over_the_limit_is_unavailable() {
    // The 64 MiB limit covers the archive, which adds a header to the file.
    let (lock, declared) = gone_file(&sri(b"never compared"));
    let send = serve(|| Ok(Box::new(io::repeat(b'x').take(64 << 20))));
    let cache = MemoryCache::default();
    over_limit(FetchedSources::fetch_with(&lock, digest(&lock), &cache, &send).err());
    let cache = MemoryCache::default();
    let inputs = FetchedSources::fetch_available(&lock, digest(&lock), &cache, &send).unwrap();
    assert!(inputs.unavailable()["gone"].contains("size limit"));
    evaluate(&inputs, declared, "inputs.lib.name").unwrap();
}

#[test]
fn a_cached_input_over_the_limit_is_unavailable() {
    struct Endless(MemoryCache, String);
    impl SourceCache for Endless {
        fn open(&self, hash: &str) -> io::Result<Option<Box<dyn Read + '_>>> {
            if hash == self.1 {
                return Ok(Some(Box::new(io::repeat(0))));
            }
            self.0.open(hash)
        }

        fn store(&self, hash: &str, nar: &[u8]) -> io::Result<()> {
            self.0.store(hash, nar)
        }
    }
    let hash = sri(b"never compared");
    let (lock, declared) = gone_file(&hash);
    let send = serve(|| panic!("the entry is cached"));
    let cache = Endless(MemoryCache::default(), hash);
    let reason = over_limit(FetchedSources::fetch_with(&lock, digest(&lock), &cache, &send).err());
    let cache = Endless(MemoryCache::default(), cache.1);
    let inputs = FetchedSources::fetch_available(&lock, digest(&lock), &cache, &send).unwrap();
    assert_eq!(inputs.unavailable()["gone"], reason);
    evaluate(&inputs, declared, "inputs.lib.name").unwrap();
    let err = evaluate(&inputs, declared, "builtins.readFile inputs.gone").unwrap_err();
    assert!(err.to_string().contains(&reason), "{err}");
}

#[test]
fn failed_transfers_spend_the_aggregate_budget() {
    // Sends some bytes, then fails.
    struct Broken(io::Take<io::Repeat>);
    impl Read for Broken {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.read(buf)? {
                0 => Err(io::ErrorKind::ConnectionReset.into()),
                read => Ok(read),
            }
        }
    }
    // Downloads run in URL order, so "gone" comes before "lib".
    let url = "https://a.example/gone.tar";
    let lock = lock_with(json!({
        "flake": false,
        "locked": {"type": "tarball", "url": url, "narHash": sri(b"gone")},
        "original": {"type": "tarball", "url": url},
    }));
    let lib = nar_from_files([("flake.nix", LIB_FLAKE, false)])
        .unwrap()
        .len();
    let broken: fn(u64) -> Response = |sent| Ok(Box::new(Broken(io::repeat(0).take(sent))));
    // A complete transfer of a kind this crate cannot unpack counts as well.
    let zip: fn(u64) -> Response =
        |sent| Ok(Box::new(b"PK\x03\x04".chain(io::repeat(0).take(sent - 4))));
    for gone in [broken, zip] {
        for (sent, fits) in [(1000, true), (1001, false), (100_000, false)] {
            let accept = Accept {
                nar_bytes: lib + 1000,
                ..Accept::AVAILABLE
            };
            let cache = MemoryCache::default();
            let send = serve(|| gone(sent));
            let inputs =
                FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, send).unwrap();
            let found = inputs.unavailable();
            assert!(found.contains_key("gone"), "{found:?}");
            assert_eq!(!found.contains_key("lib"), fits, "{sent}: {found:?}");
        }
    }
}

// "gone" is a tarball that is fetched first, then come other kinds
// of input, and last "lib" from GitHub.
fn many_hosts() -> String {
    let hash = flake_hash(GONE_FLAKE);
    let node = |kind: &str, url: &str| {
        json!({
            "flake": false,
            "locked": {"type": kind, "url": url, "narHash": hash},
            "original": {"type": kind, "url": url},
        })
    };
    let mut lock: Value =
        serde_json::from_str(&lock_with(node("tarball", "https://a.example/gone.tar"))).unwrap();
    for (label, node) in [
        ("tarball", node("tarball", "https://b.example/other.tar")),
        ("file", node("file", "https://d.example/data.json")),
        ("forge", gone_node()),
    ] {
        lock["nodes"]["root"]["inputs"][label] = json!(label);
        lock["nodes"][label] = node;
    }
    lock.to_string()
}

#[test]
fn a_used_up_limit_ends_all_requests_but_not_the_use_of_cached_inputs() {
    let lib = nar_from_files([("flake.nix", LIB_FLAKE, false)]).unwrap();
    let mut crowded = tar::Builder::new(Vec::new());
    for index in 0..20 {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(0);
        crowded
            .append_data(&mut header, format!("top/{index}"), io::empty())
            .unwrap();
    }
    let crowded = crowded.into_inner().unwrap();
    let lock = many_hosts();
    // The sizes leave room for "lib", and "gone" takes more than the rest.
    let bytes = Accept {
        nar_bytes: lib.len() + 1000,
        ..Accept::AVAILABLE
    };
    let entries = Accept {
        entries: 10,
        ..Accept::AVAILABLE
    };
    let endless: fn(&[u8]) -> Box<dyn Read> = |_| Box::new(io::repeat(0));
    let whole: fn(&[u8]) -> Box<dyn Read> = |body| Box::new(io::Cursor::new(body.to_vec()));
    for (accept, body, reason) in [(bytes, endless, "budget"), (entries, whole, "limit")] {
        for cached in [true, false] {
            let cache = MemoryCache::default();
            if cached {
                cache.store(&nar_hash(&lib), &lib).unwrap();
            }
            let requests = std::cell::RefCell::new(Vec::new());
            let send = |request: &Request<'_>| -> Response {
                requests.borrow_mut().push(request.url.to_owned());
                Ok(body(&crowded))
            };
            let inputs =
                FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, send).unwrap();
            assert_eq!(*requests.borrow(), ["https://a.example/gone.tar"]);
            let found = inputs.unavailable();
            assert!(found["gone"].contains(reason), "{found:?}");
            for label in ["tarball", "file", "forge"] {
                assert!(found[label].contains("used up"), "{found:?}");
            }
            assert_eq!(found.contains_key("lib"), !cached, "{found:?}");
            // Only the first input had a response that can be blamed.
            assert_eq!(inputs.warnings().into_keys().collect::<Vec<_>>(), ["gone"]);
        }
    }
}

#[test]
fn an_unsupported_archive_spends_what_it_unpacked() {
    // An xz file of two streams. The first one decodes to a tar header and a
    // MiB of zeros. The second one has a check type that does not exist.
    let body = BASE64_STANDARD
        .decode(
            "/Td6WFoAAATm1rRGAgAhARwAAAAQz1jM8AH/AQZdADobymMoKByst4WOqhOPU8wvJCCs66/z\
         5su6OS9R0rJqHJMO78cGDUjYriPJfMxiGXWJk1HXMISG600fp6ouJymwW2hc5zXnYwXb0yJU\
         6zF5WfBSZhlDQrsGSpx1jeivVotwoQJ6FjMYMNJbX92VU1e6bKQzzhQginXoHav8+SOkJSbs\
         tHPUFcvCyzS7ajKxfnFGcQgjAW0TVzRPHp++rnwxGp+3jTFucJ6nI1/sKMuF0ZWYin4qkfIn\
         dfcZwAaYTZj92K/VkA/EJVP49ZE2MQWlsO5vwXBNRwzRkRGqrWAdus6xJxhcWYbpZlJYvul2\
         rFnk5VsFCPnH2q38+1IrdM0dLYObFgAAAACuDJi5YJcsygABogKAhEAAOn1dFrHEZ/sCAAAA\
         AARZWv03elhaAAAPbg9m0QAAAAAAAAAAAAAAAA==",
        )
        .unwrap();
    assert!(body.len() < 1000);

    // Refused in its first header, so nothing was unpacked.
    let refused = b"\xfd7zXZ\0\0\x0f\x6e\x0f\x66\xd1\0\0\0\0".to_vec();

    let url = "https://a.example/gone.tar";
    let lock = lock_with(json!({
        "flake": false,
        "locked": {"type": "tarball", "url": url, "narHash": sri(b"gone")},
        "original": {"type": "tarball", "url": url},
    }));
    let lib = nar_from_files([("flake.nix", LIB_FLAKE, false)])
        .unwrap()
        .len();
    let entries = Accept::AVAILABLE.entries;
    for (body, nar_bytes, entries, fits) in [
        (&body, lib + (1 << 20), entries, false),
        (&body, lib + (1 << 20) + (64 << 10), entries, true),
        // The file and its directory are two entries, as in "lib".
        (&body, 2 << 20, 2, false),
        (&body, 2 << 20, 4, true),
        (&refused, lib + refused.len(), 2, true),
        (&refused, lib + refused.len() - 1, 2, false),
    ] {
        let accept = Accept {
            nar_bytes,
            entries,
            ..Accept::AVAILABLE
        };
        let send = serve(|| Ok(Box::new(io::Cursor::new(body.clone()))));
        let cache = MemoryCache::default();
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, send).unwrap();
        let found = inputs.unavailable();
        assert!(!found["gone"].contains("limit"), "{found:?}");
        assert_eq!(!found.contains_key("lib"), fits, "{nar_bytes}: {found:?}");
    }
}

#[test]
fn an_archive_below_an_unavailable_flake_is_not_indexed() {
    // Evaluation accepts at most 8 MiB of link targets in one archive.
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_size(LIB_FLAKE.len() as u64);
    tar.append_data(&mut header, "deep/flake.nix", LIB_FLAKE)
        .unwrap();
    for index in 0..2100 {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_mode(0o777);
        header.set_size(0);
        tar.append_link(&mut header, format!("deep/{index:04}"), "a".repeat(4000))
            .unwrap();
    }
    let deep = tar.into_inner().unwrap();
    let limits = jdix_store::source::TarballLimits::default();
    let (_, hash) = jdix_store::source::nar_from_unpinned_tarball(&deep, limits).unwrap();

    let node = |repo: &str, hash: &str| {
        json!({
            "locked": {"type": "github", "owner": "demo", "repo": repo, "rev": REV, "narHash": hash},
            "original": {"type": "github", "owner": "demo", "repo": repo},
        })
    };
    let fetch = |shared: bool| {
        let mut gone = gone_node();
        gone["inputs"] = json!({"deep": "deep"});
        let mut lock: Value = serde_json::from_str(&lock_with(gone)).unwrap();
        lock["nodes"]["deep"] = node("deep", &hash);
        if shared {
            lock["nodes"]["root"]["inputs"]["again"] = json!("again");
            lock["nodes"]["again"] = node("deep", &hash);
        }
        let lock = lock.to_string();
        let send = |request: &Request<'_>| -> Response {
            if request.url.starts_with("https://github.com/demo/deep/") {
                return Ok(Box::new(io::Cursor::new(deep.clone())));
            }
            serve(refused)(request)
        };
        FetchedSources::fetch_available(&lock, digest(&lock), &MemoryCache::default(), send)
            .unwrap()
    };
    let inputs = fetch(false);
    assert_eq!(inputs.unavailable().len(), 1);
    assert!(inputs.labels().any(|label| label == "deep"));
    let root = nar_from_files([
        ("flake.lock", inputs.lock().as_bytes(), false),
        (
            "flake.nix",
            br#"{
              inputs.lib.url = "github:demo/lib";
              inputs.gone.url = "gitlab:demo/gone";
              outputs = inputs: {
                packages.x86_64-linux.default = derivation {
                  name = "demo"; system = "x86_64-linux"; builder = "/never"; src = inputs.lib;
                };
              };
            }"#
            .as_slice(),
            false,
        ),
    ])
    .unwrap();
    let closure = inputs
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .unwrap();
    let planned = inputs.plan_sources(&closure).unwrap();
    assert_eq!(planned.len(), 1);

    // The same archive is indexed for a label that evaluation can use.
    let err = fetch(true)
        .closure(&root, &nar_hash(&root), "x86_64-linux", "default")
        .unwrap_err();
    assert!(err.to_string().contains("link targets exceed"), "{err}");
}

fn pack<'a>(nar: &mut Vec<u8>, tokens: impl IntoIterator<Item = &'a str>) {
    for token in tokens {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend(token.as_bytes());
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
}

const NAR_START: [&str; 4] = ["nix-archive-1", "(", "type", "directory"];

fn open_directory(nar: &mut Vec<u8>, name: &str) {
    pack(
        nar,
        ["entry", "(", "name", name, "node", "(", "type", "directory"],
    );
}

// An archive of a directory with this many empty directories in it.
fn wide(children: usize) -> Vec<u8> {
    let mut nar = Vec::with_capacity(children * 168 + 128);
    pack(&mut nar, NAR_START);
    for index in 0..children {
        open_directory(&mut nar, &format!("{index:06}"));
        pack(&mut nar, [")", ")"]);
    }
    pack(&mut nar, [")"]);
    nar
}

// An archive of directories nested this deep.
fn nested(depth: usize) -> Vec<u8> {
    let mut nar = Vec::new();
    pack(&mut nar, NAR_START);
    for _ in 0..depth {
        open_directory(&mut nar, "d");
    }
    for _ in 0..depth {
        pack(&mut nar, [")", ")"]);
    }
    pack(&mut nar, [")"]);
    nar
}

// A lock in which `copies` labels use one source that is not a flake.
fn tree_lock(hash: &str, copies: usize) -> String {
    let mut nodes = json!({
        "root": {"inputs": {"lib": "lib"}},
        "lib": github(&flake_hash(LIB_FLAKE), json!({})),
    });
    for index in 0..copies {
        let label = format!("tree{index}");
        nodes["root"]["inputs"][&label] = json!(label);
        nodes[&label] = gone_node();
        nodes[&label]["flake"] = json!(false);
        nodes[&label]["locked"]["narHash"] = json!(hash);
    }
    json!({"version": 7, "root": "root", "nodes": nodes}).to_string()
}

// Fetch with the entry read as a stream and, where supported, as a file.
fn fetch_tree(
    lock: &str,
    hash: &str,
    nar: &[u8],
) -> Vec<Result<BTreeMap<String, String>, BuildError>> {
    fn fetch(lock: &str, cache: &dyn SourceCache) -> Result<BTreeMap<String, String>, BuildError> {
        let send = serve(|| Err(io::Error::other("the entry is cached")));
        FetchedSources::fetch_available(lock, digest(lock), cache, send)
            .map(|inputs| inputs.unavailable().clone())
    }
    let memory = MemoryCache::default();
    memory.0.borrow_mut().insert(hash.to_owned(), nar.to_vec());
    let mut found = vec![fetch(lock, &memory)];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let files = super::FileCache(tempfile::tempdir().unwrap());
        files.store(hash, nar).unwrap();
        found.push(fetch(lock, &files));
    }
    found
}

// One archive holds at most this many entries. All labels together have twice as many.
const MOST: usize = 1_000_000;

fn unavailable_tree(nar: &[u8], copies: usize, reason: &str) {
    let hash = nar_hash(nar);
    for found in fetch_tree(&tree_lock(&hash, copies), &hash, nar) {
        let found = found.unwrap();
        assert_eq!(found.len(), copies, "{found:?}");
        assert!(found["tree0"].contains(reason), "{found:?}");
    }
}

#[test]
fn a_cached_tree_over_an_entry_limit_is_unavailable() {
    unavailable_tree(&wide(MOST), 1, "entry limit");
}

#[test]
fn labels_that_share_a_tree_divide_the_entries() {
    unavailable_tree(&wide(399_999), 6, "entry limit");
}

#[test]
fn a_cached_tree_with_the_most_entries_does_not_take_the_room_of_the_others() {
    let full = wide(MOST - 1);
    let hash = nar_hash(&full);
    for found in fetch_tree(&tree_lock(&hash, 1), &hash, &full) {
        assert!(found.unwrap().is_empty());
    }
    // Two would leave nothing for the third input.
    unavailable_tree(
        &full,
        2,
        "1000000 entries, too much beside the other inputs",
    );
}

#[test]
fn one_of_two_large_trees_still_fits() {
    // Four labels use each tree. Together they are over the total, and one is not.
    let trees = [wide(410_000), wide(410_001)];
    let hashes = trees.each_ref().map(|nar| nar_hash(nar));
    let cache = MemoryCache::default();
    let mut lock: Value = serde_json::from_str(&tree_lock(&hashes[0], 8)).unwrap();
    for index in 4..8 {
        lock["nodes"][format!("tree{index}")]["locked"]["narHash"] = json!(hashes[1]);
    }
    let lib = nar_from_files([("flake.nix", LIB_FLAKE, false)]).unwrap();
    cache.0.borrow_mut().insert(nar_hash(&lib), lib);
    cache.0.borrow_mut().extend(hashes.into_iter().zip(trees));
    let lock = lock.to_string();
    let send = serve(|| Err(io::Error::other("the entries are cached")));
    let found = FetchedSources::fetch_available(&lock, digest(&lock), &cache, send).unwrap();
    let missing: Vec<_> = found.unavailable().keys().cloned().collect();
    assert_eq!(missing.len(), 4, "{:?}", found.unavailable());
    let first = missing[0] == "tree0";
    let labels = if first { 0..4 } else { 4..8 };
    assert_eq!(
        missing,
        labels.map(|i| format!("tree{i}")).collect::<Vec<_>>()
    );
    // Evaluation can read the other one.
    let kept = found.source(if first { "tree4" } else { "tree0" }).unwrap();
    assert!(kept.entries().count() > 400_000);
}

// A tarball that unpacks to [wide] with this many directories.
fn wide_tar(children: usize) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(&mut gz);
    for index in 0..children {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        header.set_mtime(0);
        header.set_path(format!("top/{index:06}/")).unwrap();
        header.set_cksum();
        tar.append(&header, io::empty()).unwrap();
    }
    tar.finish().unwrap();
    drop(tar);
    gz.finish().unwrap()
}

#[test]
fn large_trees_never_take_the_room_of_others_on_any_run() {
    // The labels per tree, its size, whether the cache has it, and whether it has room.
    // The large ones come first, and only one fits. What works must work on each run.
    let trees = [
        ("tree0", 1, 450_000, false, true),
        ("tree1", 1, 450_001, false, false),
        ("tree2", 4, 25_000, false, true),
        ("tree3", 14, 100_000, true, true),
    ];
    let cache = MemoryCache::default();
    let (mut lost, mut tars) = (Vec::new(), BTreeMap::new());
    let locked = trees.map(|(repo, labels, size, cached, fits)| {
        let nar = wide(size - 1);
        let hash = nar_hash(&nar);
        if !fits {
            lost.extend((0..labels).map(|label| format!("{repo}-{label}")));
        }
        if cached {
            cache.0.borrow_mut().insert(hash.clone(), nar);
        } else {
            tars.insert(repo, wide_tar(size - 1));
        }
        (repo, labels, hash)
    });
    let lock = trees_lock(&locked);
    for run in 1..=3 {
        let send = |request: &Request<'_>| -> Response {
            let (_, tar) = tars
                .iter()
                .find(|(repo, _)| request.url.contains(&format!("/{repo}/")))
                .unwrap();
            Ok(Box::new(io::Cursor::new(tar.clone())))
        };
        let found = FetchedSources::fetch_available(&lock, digest(&lock), &cache, send);
        let found = found.unwrap();
        let missing: Vec<_> = found.unavailable().keys().cloned().collect();
        assert_eq!(missing, lost, "run {run}: {:?}", found.unavailable());
    }
}

// A lock with this many labels for each tree, which has the name of its repository.
fn trees_lock(trees: &[(&str, usize, String)]) -> String {
    let mut nodes = json!({"root": {"inputs": {}}});
    for (repo, labels, hash) in trees {
        for label in 0..*labels {
            let name = format!("{repo}-{label}");
            let mut node = json!({"flake": false});
            node["original"] = json!({"type": "github", "owner": "demo", "repo": repo});
            node["locked"] = node["original"].clone();
            node["locked"]["rev"] = json!(REV);
            node["locked"]["narHash"] = json!(hash);
            nodes["root"]["inputs"][&name] = json!(name);
            nodes[&name] = node;
        }
    }
    json!({"version": 7, "root": "root", "nodes": nodes}).to_string()
}

// Limits with zeros left out: a tree with more than 400 entries is a large one.
const SMALL: Accept<'static> = Accept {
    entries: 2_000,
    ordinary_entries: 400,
    ..Accept::AVAILABLE
};

#[test]
fn a_large_tree_works_from_download_to_evaluation() {
    let mut gone = gone_node();
    gone["flake"] = json!(false);
    gone["locked"]["narHash"] = json!(nar_hash(&wide(699)));
    let lock = lock_with(gone);
    let tar = wide_tar(699);
    let cache = MemoryCache::default();
    let declared = format!("{DECLARED} flake = false;");
    let name = r#"if builtins.pathExists (inputs.gone + "/000698") then "all" else throw "cut""#;
    let mut plans = Vec::new();
    for downloads in [2, 0] {
        let send = serve(|| Ok(Box::new(io::Cursor::new(tar.clone()))));
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), &cache, SMALL, 0, send).unwrap();
        assert!(
            inputs.unavailable().is_empty(),
            "{:?}",
            inputs.unavailable()
        );
        assert_eq!(inputs.downloads(), downloads);
        plans.push(evaluate(&inputs, &declared, name).unwrap());
    }
    assert_eq!(plans[0], plans[1]);
}

#[test]
fn a_large_tree_that_waited_in_vain_has_a_warning() {
    // The others are downloaded after it and leave nothing.
    let sizes = [("a", 1, 410), ("b", 5, 82)];
    let trees = sizes.map(|(repo, labels, size)| (repo, labels, nar_hash(&wide(size - 1))));
    let lock = trees_lock(&trees);
    let send = |request: &Request<'_>| -> Response {
        let size = if request.url.contains("/a/") { 410 } else { 82 };
        Ok(Box::new(io::Cursor::new(wide_tar(size - 1))))
    };
    let accept = Accept {
        entries: 410,
        ..SMALL
    };
    let cache = MemoryCache::default();
    let inputs =
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, send).unwrap();
    assert_eq!(inputs.unavailable().keys().collect::<Vec<_>>(), ["a-0"]);
    assert_eq!(inputs.warnings().into_keys().collect::<Vec<_>>(), ["a-0"]);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_tree_that_is_dropped_gives_its_open_file_back() {
    // "a" waits for the others and "b" does not fit, so "c" can have the only file. What
    // "b" cost then leaves too little for "a".
    let cache = super::FileCache(tempfile::tempdir().unwrap());
    let trees = [("a", 1, 410), ("b", 2, 300), ("c", 1, 10)].map(|(repo, labels, size)| {
        let nar = wide(size - 1);
        let hash = nar_hash(&nar);
        cache.store(&hash, &nar).unwrap();
        (repo, labels, hash)
    });
    let lock = trees_lock(&trees);
    let accept = Accept {
        entries: 500,
        ..SMALL
    };
    let send = serve(|| Err(io::Error::other("the entries are cached")));
    let inputs =
        FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 1, send).unwrap();
    assert_eq!(inputs.labels().collect::<Vec<_>>(), ["c-0"]);
    assert!(!inputs.nars[inputs.labels["c-0"]].is_resident());
}

#[test]
fn a_cached_tree_that_is_wrong_is_not_over_a_limit() {
    // Too many entries do not excuse other bytes than the pinned ones.
    let wrong = sri(b"other bytes");
    let mut cases = vec![(wide(MOST), wrong)];
    // The depth limit and malformed data past many entries stay errors.
    let deep = nested(65);
    let mut trailing = wide(3);
    trailing.push(0);
    for nar in [deep, trailing] {
        let hash = nar_hash(&nar);
        cases.push((nar, hash));
    }
    for (nar, hash) in cases {
        for found in fetch_tree(&tree_lock(&hash, 1), &hash, &nar) {
            let err = found.unwrap_err().to_string();
            assert!(err.contains("the cached copy is damaged"), "{err}");
        }
    }
}

#[test]
fn a_declaration_check_reports_an_exhausted_entry_budget_as_a_limit() {
    let nar = wide(399_999);
    let hash = nar_hash(&nar);
    let lib = nar_from_files([("flake.nix", LIB_FLAKE, false)]).unwrap();
    let cache = MemoryCache::default();
    cache.0.borrow_mut().insert(nar_hash(&lib), lib);
    cache.0.borrow_mut().insert(hash.clone(), nar);
    let err =
        FetchedSources::inspect_declarations(&tree_lock(&hash, 6), b"{ }", &cache, &[], false)
            .unwrap_err();
    over_limit(Some(err));
}
