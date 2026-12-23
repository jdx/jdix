//! Locks from the immutable links of the Lockable HTTP Tarball Protocol. The
//! recorded entries follow black-box runs of Nix 2.36.1.

use super::*;

const CHANNEL: &str = "https://channels.nixos.org/nixos-26.11/nixexprs.tar.xz";
const FORGE: &str = "https://forge.example.org/demo/lib/archive/main.tar.gz";
const FIXED: &str = "https://forge.example.org/api/v1/repos/demo/lib/archive/fixed.tar.gz";

/// Serves one archive for each URL, with these `Link` headers.
#[derive(Default)]
struct Linked {
    fake: Fake,
    links: BTreeMap<String, Vec<String>>,
}

impl Linked {
    fn serve(&mut self, url: &str, value: &[u8], links: &[&str]) {
        let files: &[(&str, &[u8])] = &[("flake.nix", LEAF), ("value", value)];
        self.fake
            .bodies
            .insert(url.into(), github_tarball(REV_A, files, TIME));
        let links = links.iter().map(|link| (*link).to_owned()).collect();
        self.links.insert(url.into(), links);
    }

    fn send(&self, request: &Request<'_>) -> io::Result<io::Cursor<Vec<u8>>> {
        if let (Some(slot), Some(links)) = (request.link, self.links.get(request.url)) {
            slot.set(links.join("\n")).unwrap();
        }
        self.fake.send(request)
    }
}

fn immutable(url: &str) -> String {
    format!(r#"<{url}>; rel="immutable""#)
}

fn flake(url: &str) -> String {
    format!(
        r#"{{ inputs.lib.url = "{url}";
          outputs = {{ self, lib }}: {{ v = builtins.readFile "${{lib}}/value"; r = lib.rev or "none"; }}; }}"#
    )
}

fn hash(value: &[u8]) -> String {
    sri(&flat_nar(&[("flake.nix", LEAF), ("value", value)]))
}

fn evaluate(server: &Linked, flake: &str, lock: &str, attribute: &str) -> String {
    use crate::LocalFlake;
    use crate::sources::fetch::{FetchedSources, cache::Disabled};
    use jdix_nix_eval::verified::{Attribute, AttributeRequest};
    let digest: [u8; 32] = Sha256::digest(lock).into();
    let fetched =
        FetchedSources::fetch_with(lock, digest, &Disabled, |request| server.send(request))
            .unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("flake.nix"), flake).unwrap();
    std::fs::write(dir.path().join("flake.lock"), lock).unwrap();
    LocalFlake::snapshot(dir.path(), |_| true)
        .unwrap()
        .evaluate_attribute(
            &fetched,
            "x86_64-linux",
            AttributeRequest::new(Attribute::Fragment(attribute)),
            None,
        )
        .unwrap()
        .value
        .to_json()
        .unwrap()
}

/// Lock an input whose server sends `links`. Returns its entry and the warnings.
fn lock(url: &str, links: &[&str]) -> (Value, Vec<String>) {
    let mut server = Linked::default();
    server.serve(url, b"x", links);
    let outcome = FlakeLocker::new(&flake(url), None)
        .resolve(|request| server.send(request))
        .unwrap();
    let mut lock = json(outcome.lock());
    assert_eq!(
        lock["nodes"]["lib"]["original"],
        serde_json::json!({"type": "tarball", "url": url})
    );
    (
        lock["nodes"]["lib"]["locked"].take(),
        outcome.warnings().to_vec(),
    )
}

#[test]
fn a_channel_is_locked_to_its_release_and_an_update_moves_it() {
    for (channel, release, next) in [
        (
            CHANNEL,
            "nixos/26.11/nixos-26.11.3221",
            "nixos/26.11/nixos-26.11.3300",
        ),
        (
            "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst",
            "nixpkgs/nixpkgs-27.05pre1144026",
            "nixpkgs/nixpkgs-27.05pre1144100",
        ),
        (
            "https://nixos.org/channels/nixos-unstable/nixexprs.tar.xz",
            "nixos/unstable/nixos-27.05pre1144026",
            "nixos/unstable/nixos-27.05pre1144100",
        ),
    ] {
        let file = channel.rsplit_once('/').unwrap().1;
        let mut server = Linked::default();
        let mut publish = |release: &str, rev: &str, time: u64, value: &[u8]| {
            let url = format!("https://releases.nixos.org/{release}.{}/{file}", &rev[..12]);
            let link = immutable(&format!("{url}?rev={rev}&lastModified={time}"));
            server.serve(channel, value, &[&link]);
            server.serve(&url, value, &[]);
            let entry = serde_json::json!({"type": "tarball", "url": url, "rev": rev,
                "lastModified": time, "narHash": hash(value)});
            (entry, server.links.clone(), server.fake.bodies.clone())
        };
        let (old, links, bodies) = publish(release, REV_A, 1_797_808_816, b"old");
        let (new, ..) = publish(next, REV_B, 1_797_908_816, b"new");
        let mut before = Linked::default();
        (before.links, before.fake.bodies) = (links, bodies);

        let flake = flake(channel);
        let first = FlakeLocker::new(&flake, None)
            .resolve(|request| before.send(request))
            .unwrap();
        assert!(first.warnings().is_empty(), "{:?}", first.warnings());
        assert_eq!(json(first.lock())["nodes"]["lib"]["locked"], old);
        assert_eq!(evaluate(&before, &flake, first.lock(), "v"), r#""old""#);

        // Locking again keeps the pin, and an update moves it.
        let kept = FlakeLocker::new(&flake, Some(first.lock()))
            .resolve(offline)
            .unwrap();
        assert_eq!(kept.lock(), first.lock());
        let updated = FlakeLocker::new(&flake, Some(first.lock()))
            .update_all()
            .resolve(|request| server.send(request))
            .unwrap();
        assert_eq!(json(updated.lock())["nodes"]["lib"]["locked"], new);
        assert_eq!(evaluate(&server, &flake, updated.lock(), "v"), r#""new""#);
        assert_eq!(
            evaluate(&server, &flake, updated.lock(), "r"),
            format!("\"{REV_B}\"")
        );
    }
}

#[test]
fn a_link_sets_only_the_attributes_that_it_names() {
    let entry = |extra: Value| {
        let mut entry = serde_json::json!({"type": "tarball", "url": FIXED,
            "lastModified": TIME, "narHash": hash(b"x")});
        let (all, extra) = (entry.as_object_mut().unwrap(), extra);
        all.extend(extra.as_object().unwrap().clone());
        entry
    };
    let encoded = hash(b"x")
        .replace('+', "%2B")
        .replace('/', "%2f")
        .replace('=', "%3D");
    let bare = encoded.trim_end_matches("%3D");
    for (query, extra) in [
        (String::new(), serde_json::json!({})),
        (
            format!("?rev={REV_A}&revCount=9"),
            serde_json::json!({"rev": REV_A, "revCount": 9}),
        ),
        (
            format!("?lastModified=7&narHash={encoded}"),
            serde_json::json!({"lastModified": 7}),
        ),
        // Names count decoded and a hash by its digest, as in a reference.
        (
            format!("?%72ev={REV_A}&narHash={bare}"),
            serde_json::json!({"rev": REV_A}),
        ),
    ] {
        let found = lock(FORGE, &[&immutable(&format!("{FIXED}{query}"))]);
        assert_eq!(found, (entry(extra), Vec::new()), "{query}");
    }
    let mut upper = immutable(FIXED).replace("rel=\"immutable\"", "REL=\"IMMUTABLE\"");
    assert_eq!(lock(FORGE, &[&upper]).0, entry(serde_json::json!({})));
    // The last link on the way counts, and other links do not.
    upper = immutable("https://forge.example.org/first.tar.gz");
    let next = r#"<https://forge.example.org/next>; rel="next""#;
    let found = lock(FORGE, &[&upper, &immutable(FIXED), next]);
    assert_eq!(found, (entry(serde_json::json!({})), Vec::new()));
}

/// Each lock has the URL that Nix 2.36.0 records for the link.
#[test]
fn a_link_is_recorded_in_the_encoding_of_nix() {
    for (path, recorded) in [
        ("a%7Eb.tar.gz", "a~b.tar.gz"),
        ("a.tar%2egz", "a.tar.gz"),
        ("a%2fb%2c.tar.gz", "a%2Fb%2C.tar.gz"),
        (
            "a!b$c&d'e(f)g,h;i=j+k.tar.gz",
            "a%21b%24c%26d%27e%28f%29g%2Ch%3Bi%3Dj%2Bk.tar.gz",
        ),
    ] {
        let url = format!("https://forge.example.org/{recorded}");
        let link = format!("https://forge.example.org/{path}?rev={REV_A}");
        let mut server = Linked::default();
        server.serve(FORGE, b"x", &[&immutable(&link)]);
        // Evaluation requests the recorded spelling and no other.
        server.serve(&url, b"x", &[]);
        let flake = flake(FORGE);
        let outcome = FlakeLocker::new(&flake, None)
            .resolve(|request| server.send(request))
            .unwrap();
        assert!(outcome.warnings().is_empty(), "{:?}", outcome.warnings());
        let locked = json(outcome.lock())["nodes"]["lib"]["locked"].take();
        assert_eq!(
            (&locked["url"], &locked["rev"]),
            (&url.into(), &REV_A.into())
        );
        assert_eq!(evaluate(&server, &flake, outcome.lock(), "v"), r#""x""#);
        let kept = FlakeLocker::new(&flake, Some(outcome.lock()))
            .resolve(offline)
            .unwrap();
        assert_eq!(kept.lock(), outcome.lock(), "{path}");
    }
}

#[test]
fn no_text_for_the_library_has_a_secret_of_a_link() {
    let host = "forge.example.org";
    for link in [
        format!("https://{host}/a.tar.gz?token=SECRET"),
        format!("https://{host}/a.tar.gz?rev={REV_A}&token=SECRET"),
        format!("https://{host}/a.tar.gz?dir=SECRET"),
        format!("https://{host}/a.tar.gz?SECRET"),
        format!("https://{host}/a.tar.gz#SECRET"),
        format!("https://{host}/a.tar.gz?narHash=SECRET"),
        format!("https://{host}/a.tar.gz%3Ftoken=SECRET%zz"),
        format!("https://user:SECRET@{host}/a.tar.gz"),
        format!("https://user:12/SECRET@{host}/a.tar.gz"),
        format!("https://user%3ASECRET%40{host}/a.tar.gz"),
        format!("https://{host}/u%2540SECRET/a%zz.tar.gz"),
        format!("https://{host}:8443/user@SECRET/a.tar.gz"),
        format!("https://{host}:8443/user%40SECRET/a.tar.gz"),
        format!("https://{host}:8443/x?u=user@SECRET"),
        "/a.tar.gz?token=SECRET".into(),
        "//user:SECRET@h/a.tar.gz".into(),
    ] {
        let mut server = Linked::default();
        server.serve(FORGE, b"x", &[&immutable(&link)]);
        let outcome = FlakeLocker::new(&flake(FORGE), None)
            .resolve(|request| {
                let body = server.send(request);
                let shown = format!("{request:?}");
                assert!(!shown.contains("SECRET"), "{shown}");
                body
            })
            .unwrap();
        assert_eq!(outcome.warnings().len(), 1, "{link}");
        let shown = format!("{outcome:?} {:?}", outcome.message(Path::new("flake.lock")));
        assert!(!shown.contains("SECRET"), "{shown}");
        // With a declared commit, the link is an error.
        let pinned = flake(&format!("{FORGE}?rev={REV_B}"));
        let err = FlakeLocker::new(&pinned, None)
            .resolve(|request| server.send(request))
            .unwrap_err();
        assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
    }
    let (_, warnings) = lock(FORGE, &[&immutable(&format!("{FIXED}?token=x"))]);
    assert!(
        warnings[0].contains(&format!("link '{FIXED}' that")),
        "{warnings:?}"
    );
    // The commit that a link claims can be any text.
    let mut server = Linked::default();
    server.serve(FORGE, b"x", &[&immutable(&format!("{FIXED}?rev=SECRET"))]);
    let err = FlakeLocker::new(&flake(&format!("{FORGE}?rev={REV_B}")), None)
        .resolve(|request| server.send(request))
        .unwrap_err();
    assert!(err.to_string().ends_with("names no valid commit"), "{err}");
}

#[test]
fn a_request_shows_no_credential() {
    let request = Request {
        url: "https://user:SECRET@h.example/a?token=SECRET",
        headers: &[("Authorization", "SECRET")],
        body: Some(b"SECRET"),
        final_url: None,
        link: None,
        hosts: None,
    };
    let shown = format!("{request:?}");
    assert!(shown.contains("h.example/a") && shown.contains("Authorization"));
    assert!(!shown.contains("SECRET"), "{shown}");
}

#[test]
fn a_link_with_a_user_reaches_neither_the_lock_nor_a_message() {
    for user in ["user:SECRET@", "SECRET@", "user:SECRET/x@"] {
        for path in ["a.tar.gz", "a%7Eb%2c.tar.gz"] {
            let link = format!("https://{user}forge.example.org/{path}?rev={REV_A}");
            let (locked, warnings) = lock(FORGE, &[&immutable(&link)]);
            assert_eq!(locked["url"], FORGE, "{link}");
            assert!(locked.get("rev").is_none(), "{link}");
            assert_eq!(warnings.len(), 1, "{link}");
            assert!(
                !format!("{locked} {warnings:?}").contains("SECRET"),
                "{warnings:?}"
            );
        }
    }
}

#[test]
fn other_link_headers_are_ignored() {
    for header in [
        format!(r#"<{FIXED}>; rel="next""#),
        format!("<{FIXED}>; rel=immutable"),
        format!(r#"<{FIXED}>;rel="immutable""#),
        format!(r#"<{FIXED}>; title="x"; rel="immutable""#),
        format!(r#"<https://forge.example.org/n>; rel="next", <{FIXED}>; rel="immutable""#),
        format!(r#"{FIXED}; rel="immutable""#),
        String::new(),
    ] {
        let (locked, warnings) = lock(FORGE, &[&header]);
        assert_eq!(locked["url"], FORGE, "{header}");
        assert!(warnings.is_empty(), "{header}");
    }
}

#[test]
fn a_link_that_evaluation_refuses_is_not_recorded() {
    let release = "https://releases.nixos.org/nixos/26.11/nixos-26.11.3221";
    let (short, file) = (&REV_A[..12], "nixexprs.tar.xz");
    for (declared, link) in [
        (FORGE, "/fixed.tar.gz".to_owned()),
        (FORGE, "http://forge.example.org/fixed.tar.gz".into()),
        (FORGE, "git+https://forge.example.org/lib.git".into()),
        (FORGE, "file:///etc/passwd".into()),
        (FORGE, "https://me:secret@forge.example.org/a.tar.gz".into()),
        (FORGE, "https://forge.example.org:8443/a.tar.gz".into()),
        (FORGE, "https://forge.example.org/../a.tar.gz".into()),
        (FORGE, format!("{FIXED}?token=x")),
        (FORGE, format!("{FIXED}?dir=sub")),
        (FORGE, format!("{FIXED}?rev=main")),
        (FORGE, format!("{FIXED}?rev={}", "0".repeat(40))),
        (FORGE, format!("{FIXED}?rev={REV_A}&rev={REV_B}")),
        (FORGE, format!("{FIXED}?rev={REV_A}&%72ev={REV_A}")),
        (FORGE, format!("{FIXED}?rev")),
        (FORGE, format!("{FIXED}?lastModified=soon")),
        (FORGE, format!("{FIXED}?revCount=-1")),
        (FORGE, format!("{FIXED}?narHash=sha256:00")),
        // The hosts with their own rules cannot be reached from elsewhere, and
        // a channel can only name its own releases.
        (FORGE, format!("{release}.{short}/{file}?rev={REV_A}")),
        (CHANNEL, format!("{FIXED}?rev={REV_A}")),
        (CHANNEL, format!("{release}.{short}/{file}?rev={REV_B}")),
        (
            CHANNEL,
            format!(
                "https://releases.nixos.org/nixpkgs/nixpkgs-27.05pre1.{short}/{file}?rev={REV_A}"
            ),
        ),
    ] {
        let (locked, warnings) = lock(declared, &[&immutable(&link)]);
        let plain = serde_json::json!({"type": "tarball", "url": declared,
            "lastModified": TIME, "narHash": hash(b"x")});
        assert_eq!(locked, plain, "{link}");
        let [warning] = &warnings[..] else {
            panic!("{link}: {warnings:?}");
        };
        assert!(warning.starts_with("input 'lib': "), "{warning}");
        assert!(!warning.contains("secret"), "{warning}");
    }
}

#[test]
fn a_declared_pin_and_the_link_have_to_agree() {
    let link = format!("{FIXED}?rev={REV_A}&revCount=9&lastModified=7");
    let entry = |url: &str, count: u64, time: u64| {
        serde_json::json!({"type": "tarball", "url": url, "rev": REV_A, "revCount": count,
            "lastModified": time, "narHash": hash(b"x")})
    };
    let pin = hash(b"x");
    for (pins, count, time, recorded) in [
        (format!("rev={REV_A}"), 9, 7, true),
        (format!("narHash={}", pin.replace('+', "%2B")), 9, 7, true),
        (format!("revCount=9&lastModified=7&rev={REV_A}"), 9, 7, true),
        // The entry keeps what the flake declares, as evaluation needs it.
        (format!("rev={REV_A}&revCount=8"), 8, TIME, false),
        (
            format!("rev={REV_A}&revCount=9&lastModified=8"),
            9,
            8,
            false,
        ),
    ] {
        let mut server = Linked::default();
        server.serve(FORGE, b"x", &[&immutable(&link)]);
        server.serve(FIXED, b"x", &[]);
        let flake = flake(&format!("{FORGE}?{pins}"));
        let outcome = FlakeLocker::new(&flake, None)
            .resolve(|request| server.send(request))
            .unwrap();
        let url = if recorded { FIXED } else { FORGE };
        assert_eq!(
            json(outcome.lock())["nodes"]["lib"]["locked"],
            entry(url, count, time),
            "{pins}"
        );
        assert_eq!(outcome.warnings().is_empty(), recorded, "{pins}");
        assert_eq!(evaluate(&server, &flake, outcome.lock(), "v"), r#""x""#);
        let kept = FlakeLocker::new(&flake, Some(outcome.lock()))
            .resolve(offline)
            .unwrap();
        assert_eq!(kept.lock(), outcome.lock(), "{pins}");
    }
}

#[test]
fn a_declared_directory_stays_beside_the_link() {
    let mut server = Linked::default();
    let files: &[(&str, &[u8])] = &[("sub/flake.nix", LEAF), ("sub/value", b"x")];
    let archive = github_tarball(REV_A, files, TIME);
    for url in [FORGE, FIXED] {
        server.fake.bodies.insert(url.into(), archive.clone());
    }
    let link = immutable(&format!("{FIXED}?rev={REV_A}"));
    server.links.insert(FORGE.into(), vec![link]);
    let flake = flake(&format!("{FORGE}?dir=sub"));
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| server.send(request))
        .unwrap();
    assert!(outcome.warnings().is_empty(), "{:?}", outcome.warnings());
    let node = json(outcome.lock())["nodes"]["lib"].take();
    assert_eq!(node["locked"]["url"], FIXED);
    assert_eq!(node["locked"]["rev"], REV_A);
    assert_eq!(node["locked"]["dir"], "sub");
    assert_eq!(node["original"]["dir"], "sub");
    assert_eq!(
        evaluate(&server, &flake, outcome.lock(), "r"),
        format!("\"{REV_A}\"")
    );
}

#[test]
fn a_link_with_another_hash_stops_the_lock() {
    let other = hash(b"y")
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    // Also if something else in the link would make it unusable.
    let rest = [
        "",
        "&token=%zz",
        "&token=x",
        "&rev=%zz",
        "&%zz=1",
        "&x",
        "#x",
    ];
    for rest in rest {
        let mut server = Linked::default();
        let link = immutable(&format!("{FIXED}?narHash={other}{rest}"));
        server.serve(FORGE, b"x", &[&link]);
        let error = FlakeLocker::new(&flake(FORGE), None)
            .resolve(|request| server.send(request))
            .unwrap_err()
            .to_string();
        assert!(error.contains("NAR hash mismatch"), "{rest}: {error}");
        // What follows the padding of a hash is not read.
        if matches!(rest, "" | "#x") {
            continue;
        }
        // With the right hash or none, it is only not used.
        let right = hash(b"x").replace('+', "%2B").replace('=', "%3D");
        for link in [
            format!("narHash={right}{rest}"),
            format!("lastModified=7{rest}"),
        ] {
            let (locked, warnings) = lock(FORGE, &[&immutable(&format!("{FIXED}?{link}"))]);
            assert_eq!(locked["url"], FORGE, "{link}");
            assert_eq!(warnings.len(), 1, "{link}");
        }
    }
}

#[test]
fn a_file_input_and_a_kept_entry_ask_for_no_link() {
    let url = "https://forge.example.org/data.json";
    let mut server = Linked::default();
    server.serve(url, b"x", &[&immutable(FIXED)]);
    let flake =
        format!(r#"{{ inputs.d = {{ url = "{url}"; flake = false; }}; outputs = _: {{ }}; }}"#);
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| {
            assert!(request.link.is_none());
            server.send(request)
        })
        .unwrap();
    assert_eq!(json(outcome.lock())["nodes"]["d"]["locked"]["url"], url);
}

#[test]
fn flakehub_releases_are_locked_to_their_pinned_archive() {
    let declared = "https://flakehub.com/f/demo/lib/0.1.*.tar.gz";
    let pinned = |plus: &str| {
        format!(
            "https://api.flakehub.com/f/pinned/demo/lib/0.1.106{plus}rev-{REV_A}/\
             01a1cc3b-0487-7780-ae8c-2f606ded8fcb/source.tar.gz"
        )
    };
    let link = immutable(&format!("{}?rev={REV_A}&revCount=106", pinned("+")));
    let mut server = Linked::default();
    // Both URLs are requested as the lock has them.
    let requested = declared.replace('*', "%2A");
    server.serve(&requested, b"x", &[&link]);
    server.serve(&pinned("%2B"), b"x", &[]);
    let flake = flake(declared);
    let outcome = FlakeLocker::new(&flake, None)
        .resolve(|request| server.send(request))
        .unwrap();
    assert!(outcome.warnings().is_empty(), "{:?}", outcome.warnings());
    assert_eq!(evaluate(&server, &flake, outcome.lock(), "v"), r#""x""#);
    let node = json(outcome.lock())["nodes"]["lib"].take();
    assert_eq!(node["original"]["url"], requested);
    assert_eq!(
        node["locked"],
        serde_json::json!({"type": "tarball", "url": pinned("%2B"), "rev": REV_A,
            "revCount": 106, "lastModified": TIME, "narHash": hash(b"x")})
    );
}

#[test]
fn a_fetched_flake_has_the_revision_of_its_link() {
    let mut server = Linked::default();
    let link = immutable(&format!("{FIXED}?rev={REV_A}&lastModified=7"));
    server.serve(FORGE, b"x", &[&link]);
    let prefetched = prefetch_flake(FORGE, |request| server.send(request)).unwrap();
    assert_eq!(
        prefetched.locked,
        serde_json::json!({"type": "tarball", "url": FIXED, "rev": REV_A, "lastModified": 7})
    );
    assert_eq!(prefetched.locked_url(), FIXED);
    let fetched = fetch_flake(FORGE, |request| server.send(request)).unwrap();
    assert_eq!(fetched.locked["rev"], REV_A);
}
