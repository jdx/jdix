//! A synthetic smart HTTP server for a small repository. Objects and packs
//! are written here from the published formats, without a `git` binary.

use super::pack::{Kind, Oid, object_id};
use super::{pkt, remote_failure, snapshot};
use crate::{BuildError, FetchedSources, Request};
use flate2::{Compression, write::ZlibEncoder};
use jdix_store::source::TarballLimits;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Write};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod demand;

const FLAKE: &[u8] = b"{ outputs = { self }: { }; }\n";
const RUN: &[u8] = b"#!/bin/sh\necho hi\n";
const LIB: &[u8] = b"{ }: { answer = 42; }\n";
// Each extends an earlier blob, so packs can store them as deltas.
const LIB_DEFAULT: &[u8] = b"{ }: { answer = 42; }\n# default\n";
const SUB_FLAKE: &[u8] = b"{ outputs = { self }: { }; }\n# sub\n";
const URL: &str = "https://git.example.com/team/lib.git";

#[derive(Default)]
pub(crate) struct Repo {
    objects: BTreeMap<Oid, (Kind, Vec<u8>)>,
}

impl Repo {
    fn add(&mut self, kind: Kind, data: Vec<u8>) -> Oid {
        let id = object_id(kind, &data);
        self.objects.insert(id, (kind, data));
        id
    }

    fn blob(&mut self, data: &[u8]) -> Oid {
        self.add(Kind::Blob, data.to_vec())
    }

    // Entries in Git's order, which sorts a directory as if named "name/".
    fn tree(&mut self, entries: &[(&str, &str, Oid)]) -> Oid {
        let mut entries = entries.to_vec();
        entries.sort_by_key(|(mode, name, _)| {
            let mut key = name.as_bytes().to_vec();
            if *mode == "40000" {
                key.push(b'/');
            }
            key
        });
        let mut data = Vec::new();
        for (mode, name, id) in entries {
            data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            data.extend_from_slice(&id);
        }
        self.add(Kind::Tree, data)
    }

    fn commit(&mut self, tree: Oid, parents: &[Oid], time: u64) -> Oid {
        let mut text = format!("tree {}\n", hex::encode(tree));
        for parent in parents {
            text += &format!("parent {}\n", hex::encode(parent));
        }
        text += &format!(
            "author A U Thor <a@example.com> {time} +0200\n\
             committer C O Mitter <c@example.com> {time} -0100\n\
             gpgsig -----BEGIN SSH SIGNATURE-----\n \n -----END SSH SIGNATURE-----\n\n\
             message {time}\n"
        );
        self.add(Kind::Commit, text.into_bytes())
    }

    fn tag(&mut self, target: Oid, kind: &str, name: &str) -> Oid {
        let text = format!(
            "object {}\ntype {kind}\ntag {name}\ntagger T A Gger <t@example.com> 1700000000 +0000\n\nrelease {name}\n",
            hex::encode(target)
        );
        self.add(Kind::Tag, text.into_bytes())
    }

    fn get(&self, id: &Oid) -> &(Kind, Vec<u8>) {
        &self.objects[id]
    }

    fn parents(&self, id: &Oid) -> Vec<Oid> {
        super::tree::commit(&self.get(id).1).unwrap().parents
    }

    // The commit's tree and everything below it, in pack order.
    fn tree_objects(&self, tree: Oid, out: &mut Vec<Oid>) {
        out.push(tree);
        let mut data = self.get(&tree).1.as_slice();
        while !data.is_empty() {
            let nul = data.iter().position(|&b| b == 0).unwrap();
            let mode = &data[..data.iter().position(|&b| b == b' ').unwrap()];
            let id: Oid = data[nul + 1..nul + 21].try_into().unwrap();
            match mode {
                b"40000" => self.tree_objects(id, out),
                b"160000" => {}
                _ => out.push(id),
            }
            data = &data[nul + 21..];
        }
    }

    /// A commit and everything in its tree, without duplicates.
    pub(crate) fn snapshot(&self, rev: Oid) -> Vec<Oid> {
        let mut ids = vec![rev];
        self.tree_objects(
            super::tree::commit(&self.get(&rev).1).unwrap().tree,
            &mut ids,
        );
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(*id));
        ids
    }

    fn history(&self, rev: Oid) -> Vec<Oid> {
        let mut seen = BTreeSet::new();
        let mut queue = vec![rev];
        let mut out = Vec::new();
        while let Some(id) = queue.pop() {
            if seen.insert(id) {
                out.push(id);
                queue.extend(self.parents(&id));
            }
        }
        out
    }
}

/// The fixture: three commits, the last with a tree that covers every
/// entry kind and an order that differs between Git and NAR.
pub(crate) struct Fixture {
    pub repo: Repo,
    pub rev: Oid,
    pub time: u64,
}

pub(crate) fn fixture() -> Fixture {
    let mut repo = Repo::default();
    let first_tree = {
        let flake = repo.blob(b"old\n");
        repo.tree(&[("100644", "flake.nix", flake)])
    };
    let first = repo.commit(first_tree, &[], 1_600_000_000);
    let second = repo.commit(first_tree, &[first], 1_600_000_100);
    let flake = repo.blob(FLAKE);
    let run = repo.blob(RUN);
    let link = repo.blob(b"bin/run");
    let lib = repo.blob(LIB);
    let lib_default = repo.blob(LIB_DEFAULT);
    let sub_flake = repo.blob(SUB_FLAKE);
    let bin = repo.tree(&[("100755", "run", run)]);
    let lib_dir = repo.tree(&[("100644", "default.nix", lib_default)]);
    // A legacy group-writable mode reads as a regular file.
    let sub = repo.tree(&[("100664", "flake.nix", sub_flake)]);
    let root = repo.tree(&[
        ("40000", "bin", bin),
        ("100644", "flake.nix", flake),
        ("40000", "lib", lib_dir),
        ("100644", "lib.nix", lib),
        ("120000", "run", link),
        ("40000", "sub", sub),
        ("160000", "vendor", [0xab; 20]),
    ]);
    let time = 1_700_000_000;
    // A merge of both earlier commits: four commits reachable in total.
    let side = repo.commit(first_tree, &[first], 1_650_000_000);
    let rev = repo.commit(root, &[second, side], time);
    Fixture { repo, rev, time }
}

// The expected NAR, written token by token from the published format.
pub(crate) fn expected_nar() -> Vec<u8> {
    let file = |contents: &'static [u8]| -> Vec<&'static [u8]> {
        vec![b"(", b"type", b"regular", b"contents", contents, b")"]
    };
    let entry = |name: &'static [u8], node: Vec<&'static [u8]>| {
        let mut tokens: Vec<&[u8]> = vec![b"entry", b"(", b"name", name, b"node"];
        tokens.extend(node);
        tokens.push(b")");
        tokens
    };
    let dir = |entries: Vec<Vec<&'static [u8]>>| {
        let mut tokens: Vec<&[u8]> = vec![b"(", b"type", b"directory"];
        tokens.extend(entries.into_iter().flatten());
        tokens.push(b")");
        tokens
    };
    let exec: Vec<&[u8]> = vec![
        b"(",
        b"type",
        b"regular",
        b"executable",
        b"",
        b"contents",
        RUN,
        b")",
    ];
    let mut tokens: Vec<&[u8]> = vec![b"nix-archive-1"];
    tokens.extend(dir(vec![
        entry(b"bin", dir(vec![entry(b"run", exec)])),
        entry(b"flake.nix", file(FLAKE)),
        entry(b"lib", dir(vec![entry(b"default.nix", file(LIB_DEFAULT))])),
        entry(b"lib.nix", file(LIB)),
        entry(
            b"run",
            vec![b"(", b"type", b"symlink", b"target", b"bin/run", b")"],
        ),
        entry(b"sub", dir(vec![entry(b"flake.nix", file(SUB_FLAKE))])),
        entry(b"vendor", dir(vec![])),
    ]));
    let mut out = Vec::new();
    for token in tokens {
        out.extend_from_slice(&(token.len() as u64).to_le_bytes());
        out.extend_from_slice(token);
        out.resize(out.len().next_multiple_of(8), 0);
    }
    out
}

pub(crate) fn sri(bytes: &[u8]) -> String {
    use base64::prelude::*;
    format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)))
}

fn digest(lock: &str) -> [u8; 32] {
    Sha256::digest(lock).into()
}

fn lock(locked: Value) -> String {
    json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"src": "src"}},
        "src": {"locked": locked, "original": {"type": "git", "url": URL}},
    }})
    .to_string()
}

fn shallow(fixture: &Fixture) -> Value {
    json!({
        "type": "git", "url": URL, "ref": "refs/heads/main", "rev": hex::encode(fixture.rev),
        "narHash": sri(&expected_nar()), "lastModified": fixture.time, "shallow": true,
    })
}

fn deep(fixture: &Fixture) -> Value {
    let mut locked = shallow(fixture);
    locked["shallow"] = json!(false);
    locked["revCount"] = json!(4);
    locked
}

// Encode a delta that copies all of `base` and inserts the rest of `target`.
fn delta(base: &[u8], target: &[u8]) -> Vec<u8> {
    assert!(target.starts_with(base) && !base.is_empty() && base.len() < 1 << 24);
    let mut out = Vec::new();
    for mut size in [base.len(), target.len()] {
        loop {
            let byte = (size & 0x7f) as u8;
            size >>= 7;
            out.push(byte | if size > 0 { 0x80 } else { 0 });
            if size == 0 {
                break;
            }
        }
    }
    // Copy from offset 0 with a three-byte size.
    out.push(0x80 | 0x10 | 0x20 | 0x40);
    out.extend_from_slice(&(base.len() as u32).to_le_bytes()[..3]);
    for chunk in target[base.len()..].chunks(127) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn entry_header(out: &mut Vec<u8>, kind: u8, mut size: usize) {
    let mut byte = (kind << 4) | (size & 15) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

fn ofs_distance(out: &mut Vec<u8>, mut distance: usize) {
    let mut bytes = vec![(distance & 0x7f) as u8];
    distance >>= 7;
    while distance > 0 {
        distance -= 1;
        bytes.push(0x80 | (distance & 0x7f) as u8);
        distance >>= 7;
    }
    bytes.reverse();
    out.extend(bytes);
}

/// Write a pack. With `deltas`, a blob that extends an earlier blob is
/// stored as a delta, alternating between offset and reference deltas.
pub(crate) fn pack(repo: &Repo, ids: &[Oid], deltas: bool) -> Vec<u8> {
    let mut out = b"PACK".to_vec();
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(ids.len() as u32).to_be_bytes());
    let mut blobs: Vec<(usize, Oid)> = Vec::new();
    let mut use_offset = true;
    for id in ids {
        let (kind, data) = repo.get(id);
        let offset = out.len();
        let base = blobs.iter().rev().copied().find(|(_, base)| {
            let base = &repo.get(base).1;
            deltas && data.starts_with(base) && data.len() > base.len()
        });
        if let Some((base_offset, base_id)) = base {
            let delta = delta(&repo.get(&base_id).1, data);
            if use_offset {
                entry_header(&mut out, 6, delta.len());
                ofs_distance(&mut out, offset - base_offset);
            } else {
                entry_header(&mut out, 7, delta.len());
                out.extend_from_slice(&base_id);
            }
            use_offset = !use_offset;
            out.extend(zlib(&delta));
        } else {
            let code = match kind {
                Kind::Commit => 1,
                Kind::Tree => 2,
                Kind::Blob => 3,
                Kind::Tag => 4,
            };
            entry_header(&mut out, code, data.len());
            out.extend(zlib(data));
        }
        if *kind == Kind::Blob {
            blobs.push((offset, *id));
        }
    }
    let checksum = Sha1::digest(&out);
    out.extend_from_slice(&checksum);
    out
}

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Normal,
    // Advertise no shallow or filter support.
    Plain,
    // Answer with a version 0 ref advertisement.
    Version0,
    // Announce protocol version 1.
    Version1,
    // Advertise filter but reject tree filters.
    RefuseTreeFilter,
    CorruptPack,
    OmitRev,
    SideBandError,
}

pub(crate) struct Server {
    pub repo: Repo,
    pub refs: BTreeMap<String, (Oid, Option<Oid>)>,
    pub mode: Mode,
    pub deltas: bool,
    // Extra copies of one blob in every pack.
    pub repeats: usize,
    // Extra 60,000-byte lines in the capability advertisement.
    pub padding: usize,
    pub log: RefCell<Vec<String>>,
}

impl Server {
    pub(crate) fn new(repo: Repo) -> Self {
        Self {
            repo,
            refs: BTreeMap::new(),
            mode: Mode::Normal,
            deltas: false,
            repeats: 0,
            padding: 0,
            log: RefCell::default(),
        }
    }

    pub(crate) fn respond(&self, request: &Request<'_>) -> io::Result<io::Cursor<Vec<u8>>> {
        self.respond_at(URL, request)
    }

    pub(crate) fn respond_at(
        &self,
        base: &str,
        request: &Request<'_>,
    ) -> io::Result<io::Cursor<Vec<u8>>> {
        let mut response = Vec::new();
        if request.url == format!("{base}/info/refs?service=git-upload-pack") {
            assert_eq!(request.body, None);
            assert_eq!(request.headers, [("Git-Protocol", "version=2")]);
            self.log.borrow_mut().push("info/refs".into());
            pkt::write_line(&mut response, "# service=git-upload-pack");
            pkt::write_flush(&mut response);
            if let Mode::Version1 = self.mode {
                pkt::write_line(&mut response, "version 1");
            }
            if let Mode::Version0 | Mode::Version1 = self.mode {
                let rev = "0".repeat(40);
                pkt::write_line(&mut response, &format!("{rev} HEAD\0multi_ack"));
                pkt::write_flush(&mut response);
                return Ok(io::Cursor::new(response));
            }
            pkt::write_line(&mut response, "version 2");
            pkt::write_line(&mut response, "agent=git/synthetic");
            pkt::write_line(&mut response, "ls-refs=unborn");
            match self.mode {
                Mode::Plain => pkt::write_line(&mut response, "fetch"),
                _ => pkt::write_line(&mut response, "fetch=shallow wait-for-done filter"),
            }
            pkt::write_line(&mut response, "object-format=sha1");
            for _ in 0..self.padding {
                pkt::write_line(&mut response, &format!("x-pad={}", "x".repeat(60_000)));
            }
            pkt::write_flush(&mut response);
            return Ok(io::Cursor::new(response));
        }
        assert_eq!(request.url, format!("{base}/git-upload-pack"));
        assert_eq!(request.headers, super::UPLOAD_PACK_HEADERS);
        let body = request.body.expect("a POST");
        let mut reader = pkt::Reader::new(body);
        let mut args = Vec::new();
        while let Ok(packet) = reader.next() {
            if let pkt::Packet::Data(data) = packet {
                args.push(String::from_utf8(pkt::text(data).unwrap().to_vec()).unwrap());
            }
        }
        if args.first().map(String::as_str) == Some("command=ls-refs") {
            assert_eq!(args.get(1).map(String::as_str), Some("object-format=sha1"));
            let peel = args[2..].iter().any(|arg| arg == "peel");
            let prefixes: Vec<&str> = args[2..]
                .iter()
                .filter_map(|arg| arg.strip_prefix("ref-prefix "))
                .collect();
            self.log
                .borrow_mut()
                .push(format!("ls-refs {}", args[2..].join(",")));
            for (name, (id, peeled)) in &self.refs {
                if !prefixes.is_empty() && !prefixes.iter().any(|p| name.starts_with(p)) {
                    continue;
                }
                let mut line = format!("{} {name}", hex::encode(id));
                if peel && let Some(peeled) = peeled {
                    line.push_str(&format!(" peeled:{}", hex::encode(peeled)));
                }
                pkt::write_line(&mut response, &line);
            }
            pkt::write_flush(&mut response);
            return Ok(io::Cursor::new(response));
        }
        assert_eq!(args[..2], ["command=fetch", "object-format=sha1"]);
        assert_eq!(args.last().map(String::as_str), Some("done"));
        let want: Oid = hex::decode(
            args.iter()
                .find_map(|arg| arg.strip_prefix("want "))
                .unwrap(),
        )
        .unwrap()
        .try_into()
        .unwrap();
        let deepen = args.iter().any(|arg| arg == "deepen 1");
        let filter = args.iter().any(|arg| arg == "filter tree:0");
        let summary = args[2..args.len() - 1].join(",");
        self.log.borrow_mut().push(format!("upload-pack {summary}"));
        if filter && matches!(self.mode, Mode::RefuseTreeFilter) {
            pkt::write_line(&mut response, "ERR filter 'tree' not supported");
            return Ok(io::Cursor::new(response));
        }
        let mut tag_ids = Vec::new();
        let mut target = want;
        while let (Kind::Tag, data) = self.repo.get(&target) {
            if !matches!(self.mode, Mode::OmitRev) || target != want {
                tag_ids.push(target);
            }
            match super::tree::peel_tag(data) {
                Ok(object) => target = object,
                Err(_) => break,
            }
        }
        let mut ids = tag_ids;
        let commits = match self.repo.get(&target).0 {
            Kind::Commit if deepen => vec![target],
            Kind::Commit => self.repo.history(target),
            Kind::Tree => {
                self.repo.tree_objects(target, &mut ids);
                Vec::new()
            }
            _ => {
                ids.push(target);
                Vec::new()
            }
        };
        for commit in commits {
            if matches!(self.mode, Mode::OmitRev) && commit == target {
                continue;
            }
            ids.push(commit);
            if !filter {
                let tree = super::tree::commit(&self.repo.get(&commit).1).unwrap().tree;
                self.repo.tree_objects(tree, &mut ids);
            }
        }
        let mut seen = BTreeSet::new();
        ids.retain(|id| seen.insert(*id));
        if let Some(blob) = ids
            .iter()
            .copied()
            .find(|id| self.repo.get(id).0 == Kind::Blob)
        {
            ids.extend(std::iter::repeat_n(blob, self.repeats));
        }
        let mut pack = pack(&self.repo, &ids, self.deltas);
        if let Mode::CorruptPack = self.mode {
            let middle = pack.len() / 2;
            pack[middle] ^= 1;
        }
        if deepen {
            pkt::write_line(&mut response, "shallow-info");
            pkt::write_line(&mut response, &format!("shallow {}", hex::encode(want)));
            pkt::write_delim(&mut response);
        }
        pkt::write_line(&mut response, "packfile");
        let band = |response: &mut Vec<u8>, band: u8, data: &[u8]| {
            response.extend_from_slice(format!("{:04x}", data.len() + 5).as_bytes());
            response.push(band);
            response.extend_from_slice(data);
        };
        band(&mut response, 2, b"Enumerating objects: done.\n");
        if let Mode::SideBandError = self.mode {
            band(&mut response, 3, b"upload-pack: not our ref");
        }
        for chunk in pack.chunks(1000) {
            band(&mut response, 1, chunk);
        }
        pkt::write_flush(&mut response);
        Ok(io::Cursor::new(response))
    }
}

fn fetch(server: &Server, lock: &str) -> Result<FetchedSources, BuildError> {
    FetchedSources::fetch_with(
        lock,
        digest(lock),
        &super::super::cache::Disabled,
        |request| server.respond(request),
    )
}

#[test]
fn fetching_inputs_reports_each_one() {
    use jdix_core::progress::{Event, Outcome, Recorder, outcomes};
    let fixture = fixture();
    let lock = lock(shallow(&fixture));
    let server = Server::new(fixture.repo);
    let (fetched, events) = Recorder::record(|| fetch(&server, &lock));
    fetched.unwrap();
    assert!(matches!(
        &events[0],
        Event::Start { label, total: Some(1), parent: None, .. } if label == "fetching flake inputs"
    ));
    let progress: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Message { message, .. } => Some(message.clone()),
            Event::Advance { by, .. } => Some(format!("+{by}")),
            _ => None,
        })
        .collect();
    assert_eq!(progress, ["src", "+1"]);
    assert_eq!(
        outcomes(&events),
        [("fetching flake inputs".to_owned(), Outcome::Done)]
    );
}

#[test]
fn fetches_a_shallow_git_input() {
    let fixture = fixture();
    let (rev, time) = (fixture.rev, fixture.time);
    let lock = lock(shallow(&fixture));
    let server = Server::new(fixture.repo);
    let fetched = fetch(&server, &lock).unwrap();
    assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
    assert_eq!(fetched.downloads(), 1);
    assert_eq!(
        *server.log.borrow(),
        [
            "info/refs".to_owned(),
            format!(
                "upload-pack no-progress,ofs-delta,deepen 1,want {}",
                hex::encode(rev)
            ),
        ]
    );
    let info = fetched.git_source_info("src").unwrap();
    assert_eq!(info.rev, hex::encode(rev));
    assert_eq!(info.short_rev(), &hex::encode(rev)[..7]);
    assert_eq!(
        (info.shallow, info.last_modified, info.rev_count),
        (true, Some(time), None)
    );
}

#[test]
fn checks_rev_count_against_history() {
    let fixture = fixture();
    let rev = hex::encode(fixture.rev);
    let mut locked = deep(&fixture);
    let mut server = Server::new(fixture.repo);
    server.deltas = true;
    let fetched = fetch(&server, &lock(locked.clone())).unwrap();
    assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
    assert_eq!(fetched.git_source_info("src").unwrap().rev_count, Some(4));
    assert_eq!(
        server.log.borrow()[2],
        format!("upload-pack no-progress,ofs-delta,filter tree:0,want {rev}")
    );

    locked["revCount"] = json!(5);
    let err = fetch(&server, &lock(locked.clone())).err().unwrap();
    assert!(
        err.to_string()
            .contains("revCount mismatch: locked 5, history has 4"),
        "{err}"
    );

    // Without shallow support, the one full fetch also gives the history.
    locked["revCount"] = json!(4);
    server.mode = Mode::Plain;
    server.log.borrow_mut().clear();
    let fetched = fetch(&server, &lock(locked.clone())).unwrap();
    assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
    assert_eq!(
        *server.log.borrow(),
        [
            "info/refs".to_owned(),
            format!("upload-pack no-progress,ofs-delta,want {rev}"),
        ]
    );

    // A server can advertise filter and still refuse tree filters.
    server.mode = Mode::RefuseTreeFilter;
    server.log.borrow_mut().clear();
    let fetched = fetch(&server, &lock(locked)).unwrap();
    assert_eq!(fetched.git_source_info("src").unwrap().rev_count, Some(4));
    assert_eq!(
        server.log.borrow()[2..],
        [
            format!("upload-pack no-progress,ofs-delta,filter tree:0,want {rev}"),
            format!("upload-pack no-progress,ofs-delta,want {rev}"),
        ]
    );
}

#[test]
fn keeps_the_whole_tree_for_dir() {
    let fixture = fixture();
    let mut locked = shallow(&fixture);
    locked["dir"] = json!("sub");
    let lock = lock(locked);
    let server = Server::new(fixture.repo);
    let fetched = fetch(&server, &lock).unwrap();
    // narHash covers the entire repository, as in Nix.
    assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
}

#[test]
fn rejects_a_nar_hash_mismatch() {
    let fixture = fixture();
    let mut locked = shallow(&fixture);
    locked["narHash"] = json!(sri(b"something else"));
    let lock = lock(locked);
    let server = Server::new(fixture.repo);
    let err = fetch(&server, &lock).err().unwrap();
    assert!(
        matches!(&err, BuildError::Invalid(message) if message.contains("source NAR SHA-256 mismatch") && message.contains(&sri(b"something else")) && message.contains(&sri(&expected_nar()))),
        "{err}"
    );

    let mut locked = shallow(&self::fixture());
    locked["lastModified"] = json!(1);
    let err = fetch(&server, &self::lock(locked)).err().unwrap();
    assert!(err.to_string().contains("lastModified mismatch"), "{err}");
}

#[test]
fn rejects_unusable_pins_before_any_request() {
    let fixture = fixture();
    let never = |_: &Request<'_>| -> io::Result<&[u8]> { panic!("unexpected request") };
    let cases = [
        ("rev", json!(&hex::encode(fixture.rev)[..12]), false),
        ("url", json!("ssh://git@git.example.com/team/lib.git"), true),
        ("url", json!("http://git.example.com/team/lib.git"), true),
        (
            "url",
            json!("https://user:token@git.example.com/lib.git"),
            true,
        ),
        ("lfs", json!(true), true),
    ];
    for (key, value, unsupported) in cases {
        let mut locked = shallow(&fixture);
        locked[key] = value.clone();
        let lock = lock(locked);
        let err =
            FetchedSources::fetch_with(&lock, digest(&lock), &super::super::cache::Disabled, never)
                .err()
                .unwrap();
        assert_eq!(
            matches!(err, BuildError::Unsupported(_)),
            unsupported,
            "{key} = {value}: {err}"
        );
        assert!(!err.to_string().contains("token"), "{err}");
    }

    // git+file:// with submodules = true is rejected before any request.
    let mut file_sub = shallow(&fixture);
    file_sub["url"] = json!("file:///srv/lib.git");
    file_sub["submodules"] = json!(true);
    let file_sub_lock = lock(file_sub);
    let err = FetchedSources::fetch_with(
        &file_sub_lock,
        digest(&file_sub_lock),
        &super::super::cache::Disabled,
        never,
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, BuildError::Unsupported(message) if message.contains("git+file submodules")),
        "{err}"
    );

    // A transport that cannot POST cannot fetch git inputs.
    let lock = lock(shallow(&fixture));
    let err = FetchedSources::fetch(&lock, digest(&lock), |_: &str| -> io::Result<&[u8]> {
        panic!("unexpected request")
    })
    .err()
    .unwrap();
    assert!(
        matches!(&err, BuildError::Unsupported(message) if message.contains("fetch_with")),
        "{err}"
    );
}

#[test]
fn fails_closed_on_server_problems() {
    let lock = lock(shallow(&fixture()));
    for (mode, expected) in [
        (Mode::Version0, "protocol version 2"),
        (Mode::Version1, "protocol version 2"),
        (Mode::CorruptPack, "checksum mismatch"),
        (Mode::OmitRev, "does not contain the locked rev"),
        (
            Mode::SideBandError,
            "git server error: upload-pack: not our ref",
        ),
    ] {
        let mut server = Server::new(fixture().repo);
        server.mode = mode;
        let err = fetch(&server, &lock).err().unwrap();
        assert!(err.to_string().contains(expected), "{expected}: {err}");
    }

    let err = FetchedSources::fetch_with(
        &lock,
        digest(&lock),
        &super::super::cache::Disabled,
        |_| -> io::Result<&[u8]> { Err(io::Error::new(io::ErrorKind::TimedOut, "offline")) },
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, BuildError::Fetch { url, .. } if url.ends_with("/info/refs?service=git-upload-pack")),
        "{err}"
    );

    // An endless response stops at the advertisement budget.
    let err =
        FetchedSources::fetch_with(&lock, digest(&lock), &super::super::cache::Disabled, |_| {
            Ok(io::repeat(b'0'))
        })
        .err()
        .unwrap();
    assert!(err.to_string().contains("budget"), "{err}");
}

#[test]
fn a_server_refusal_is_a_failed_fetch_and_not_malformed_data() {
    let lock = lock(shallow(&fixture()));
    let cache = super::super::cache::Disabled;
    let upload = format!("{URL}/git-upload-pack");
    let refuse_at = |refused: &'static str| {
        let server = Server::new(fixture().repo);
        move |request: &Request<'_>| {
            if request.url.ends_with(refused) {
                let mut response = Vec::new();
                pkt::write_line(&mut response, "ERR access denied");
                return Ok(io::Cursor::new(response));
            }
            server.respond(request)
        }
    };
    let side_band = {
        let mut server = Server::new(fixture().repo);
        server.mode = Mode::SideBandError;
        move |request: &Request<'_>| server.respond(request)
    };
    type Send<'a> = &'a dyn Fn(&Request<'_>) -> io::Result<io::Cursor<Vec<u8>>>;
    for (send, reason) in [
        (
            &refuse_at("/info/refs?service=git-upload-pack") as Send<'_>,
            "access denied",
        ),
        (&refuse_at("/git-upload-pack"), "access denied"),
        (&side_band, "not our ref"),
    ] {
        let err = FetchedSources::fetch_with(&lock, digest(&lock), &cache, send)
            .err()
            .unwrap();
        // As in 1.2.0.
        assert!(
            matches!(&err, BuildError::Invalid(message) if message.contains(reason)),
            "{err}"
        );
        let inputs = FetchedSources::fetch_available(&lock, digest(&lock), &cache, send).unwrap();
        let found = &inputs.unavailable()["src"];
        assert!(found.contains(URL) && found.contains(reason), "{found}");
    }

    // What the server did send is still checked, whether used or not.
    let malformed = |request: &Request<'_>| {
        if request.url == upload {
            return Ok(io::Cursor::new(b"0010short".to_vec()));
        }
        Server::new(fixture().repo).respond(request)
    };
    let corrupt = |mode| {
        let mut server = Server::new(fixture().repo);
        server.mode = mode;
        move |request: &Request<'_>| server.respond(request)
    };
    for (send, reason) in [
        (&malformed as Send<'_>, "truncated git pkt-line"),
        (&corrupt(Mode::CorruptPack), "checksum mismatch"),
        (&corrupt(Mode::OmitRev), "does not contain the locked rev"),
    ] {
        let err = FetchedSources::fetch_available(&lock, digest(&lock), &cache, send)
            .err()
            .unwrap();
        assert!(
            matches!(&err, BuildError::Invalid(message) if message.contains(reason)),
            "{err}"
        );
    }
}

#[test]
fn a_repository_refused_after_parsing_spends_what_it_unpacked_to() {
    use super::super::{Accept, MAX_ENTRIES};
    // 1 MiB of zeros in a small pack, and a submodule that cannot be fetched.
    let mut repo = Repo::default();
    let zeros = repo.blob(&vec![0; 1 << 20]);
    let modules = repo.blob(b"[submodule \"s\"]\n\tpath = s\n\turl = ssh://git@sub.example/s\n");
    let tree = repo.tree(&[
        ("100644", ".gitmodules", modules),
        ("160000", "s", [1; 20]),
        ("100644", "zeros", zeros),
    ]);
    let rev = hex::encode(repo.commit(tree, &[], 1_700_000_000));
    let server = Server::new(repo);
    // These sort after the first input.
    let other = "https://z.example/other.tar";
    let other_git = "https://z.example/repo";
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"a": "a", "b": "b", "c": "c"}},
        "a": {
            "locked": {
                "type": "git", "url": URL, "rev": rev, "submodules": true,
                "narHash": sri(b"never compared"),
            },
            "original": {"type": "git", "url": URL, "submodules": true},
        },
        "b": {
            "flake": false,
            "locked": {"type": "tarball", "url": other, "narHash": sri(b"other")},
            "original": {"type": "tarball", "url": other},
        },
        "c": {
            "flake": false,
            "locked": {
                "type": "git", "url": other_git, "rev": rev, "narHash": sri(b"other"),
            },
            "original": {"type": "git", "url": other_git},
        },
    }})
    .to_string();
    // Without a limit in reach, both others are requested. They are
    // unavailable either way.
    for (nar_bytes, entries, requested) in [
        (4 << 20, MAX_ENTRIES, 2),
        (1 << 20, MAX_ENTRIES, 0),
        (4 << 20, 4, 0),
    ] {
        let accept = Accept {
            nar_bytes,
            entries,
            ..Accept::AVAILABLE
        };
        let asked = std::cell::Cell::new(0);
        let cache = MemoryCache::default();
        let inputs =
            FetchedSources::fetch_inner(&lock, digest(&lock), &cache, accept, 0, |request| {
                if request.url.starts_with("https://z.example/") {
                    asked.set(asked.get() + 1);
                    return Err(io::ErrorKind::TimedOut.into());
                }
                server.respond(request)
            })
            .unwrap();
        let reasons = inputs.unavailable();
        assert_eq!(reasons.len(), 3, "{reasons:?}");
        assert!(!reasons["a"].contains("limit"), "{reasons:?}");
        assert_eq!(asked.get(), requested, "{reasons:?}");
    }
}

#[test]
fn checks_every_label_sharing_a_commit() {
    let fixture = fixture();
    let base = deep(&fixture);
    let mut unchecked = base.clone();
    unchecked.as_object_mut().unwrap().remove("revCount");
    let two = |second: Value| {
        json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": "a", "b": "b"}},
            "a": {"locked": unchecked, "original": {"type": "git", "url": URL}},
            "b": {"locked": second, "original": {"type": "git", "url": URL}},
        }})
        .to_string()
    };
    let server = Server::new(fixture.repo);

    // Identical claims share one download.
    let lock = two(unchecked.clone());
    assert_eq!(fetch(&server, &lock).unwrap().downloads(), 1);

    // A sibling's revCount is checked even when another label omits it.
    let lock = two(base.clone());
    let fetched = fetch(&server, &lock).unwrap();
    assert_eq!(fetched.downloads(), 2);
    assert_eq!(fetched.git_source_info("b").unwrap().rev_count, Some(4));
    let mut wrong = base.clone();
    wrong["revCount"] = json!(9);
    let err = fetch(&server, &two(wrong)).err().unwrap();
    assert!(err.to_string().contains("revCount mismatch"), "{err}");
    let mut wrong = unchecked.clone();
    wrong["lastModified"] = json!(1);
    let err = fetch(&server, &two(wrong)).err().unwrap();
    assert!(err.to_string().contains("lastModified mismatch"), "{err}");
}

#[derive(Default)]
struct MemoryCache(RefCell<BTreeMap<String, Vec<u8>>>);

impl crate::SourceCache for MemoryCache {
    fn open(&self, nar_hash: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(self
            .0
            .borrow()
            .get(nar_hash)
            .map(|nar| Box::new(io::Cursor::new(nar.clone())) as Box<dyn io::Read>))
    }

    fn store(&self, nar_hash: &str, nar: &[u8]) -> io::Result<()> {
        self.0.borrow_mut().insert(nar_hash.into(), nar.to_vec());
        Ok(())
    }
}

#[test]
fn a_sibling_download_never_stands_in_for_git_checks() {
    let fixture = fixture();
    let base = deep(&fixture);
    let mut unchecked = base.clone();
    unchecked.as_object_mut().unwrap().remove("revCount");
    let two = |second: Value| {
        json!({"version": 7, "root": "root", "nodes": {
            "root": {"inputs": {"a": "a", "b": "b"}},
            "a": {"locked": unchecked, "original": {"type": "git", "url": URL}},
            "b": {"locked": second, "original": {"type": "git", "url": URL}},
        }})
        .to_string()
    };
    let server = Server::new(fixture.repo);
    let with_cache = |lock: &str, cache: &MemoryCache| {
        FetchedSources::fetch_with(lock, digest(lock), cache, |request| server.respond(request))
    };

    // On a cold cache, b's wrong revCount is still checked.
    let mut wrong = base.clone();
    wrong["revCount"] = json!(9);
    let err = with_cache(&two(wrong), &MemoryCache::default())
        .err()
        .unwrap();
    assert!(err.to_string().contains("revCount mismatch"), "{err}");

    let cache = MemoryCache::default();
    let fetched = with_cache(&two(base.clone()), &cache).unwrap();
    assert_eq!(fetched.downloads(), 2);

    // An entry cached before the fetch is trusted, as Nix trusts a store path.
    let lock = two(base);
    let fetched =
        FetchedSources::fetch_with(&lock, digest(&lock), &cache, |_| -> io::Result<&[u8]> {
            panic!("unexpected request")
        })
        .unwrap();
    assert_eq!(fetched.downloads(), 0);
}

// Holds a NAR that another writer publishes once the fetch has started.
struct LateCache {
    nar: Vec<u8>,
    published: std::cell::Cell<bool>,
}

impl crate::SourceCache for LateCache {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        Ok(self
            .published
            .get()
            .then(|| Box::new(self.nar.as_slice()) as Box<dyn io::Read>))
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_concurrent_cache_write_never_stands_in_for_git_checks() {
    let fixture = fixture();
    let mut unchecked = deep(&fixture);
    unchecked.as_object_mut().unwrap().remove("revCount");
    let mut wrong = deep(&fixture);
    wrong["revCount"] = json!(9);
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"a": "a", "b": "b"}},
        "a": {"locked": unchecked, "original": {"type": "git", "url": URL}},
        "b": {"locked": wrong, "original": {"type": "git", "url": URL}},
    }})
    .to_string();
    let server = Server::new(fixture.repo);
    let cache = LateCache {
        nar: expected_nar(),
        published: false.into(),
    };
    let err = FetchedSources::fetch_with(&lock, digest(&lock), &cache, |request| {
        cache.published.set(true);
        server.respond(request)
    })
    .err()
    .unwrap();
    assert!(err.to_string().contains("revCount mismatch"), "{err}");
}

// Counts readers that are open at the same time.
struct CountingCache {
    nar: Vec<u8>,
    open: std::rc::Rc<std::cell::Cell<usize>>,
    peak: std::cell::Cell<usize>,
}

struct Counted<'a>(&'a [u8], std::rc::Rc<std::cell::Cell<usize>>);

impl io::Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.1.set(self.1.get() - 1);
    }
}

impl crate::SourceCache for CountingCache {
    fn open(&self, _: &str) -> io::Result<Option<Box<dyn io::Read + '_>>> {
        self.open.set(self.open.get() + 1);
        self.peak.set(self.peak.get().max(self.open.get()));
        Ok(Some(Box::new(Counted(&self.nar, self.open.clone()))))
    }

    fn store(&self, _: &str, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn opens_one_cache_reader_at_a_time() {
    let fixture = fixture();
    let full = deep(&fixture);
    let mut time_only = full.clone();
    time_only.as_object_mut().unwrap().remove("revCount");
    let mut count_only = full.clone();
    count_only.as_object_mut().unwrap().remove("lastModified");
    let lock = json!({"version": 7, "root": "root", "nodes": {
        "root": {"inputs": {"a": "a", "b": "b", "c": "c"}},
        "a": {"locked": full, "original": {"type": "git", "url": URL}},
        "b": {"locked": time_only, "original": {"type": "git", "url": URL}},
        "c": {"locked": count_only, "original": {"type": "git", "url": URL}},
    }})
    .to_string();
    let cache = CountingCache {
        nar: expected_nar(),
        open: Default::default(),
        peak: Default::default(),
    };
    let fetched =
        FetchedSources::fetch_with(&lock, digest(&lock), &cache, |_| -> io::Result<&[u8]> {
            panic!("unexpected request")
        })
        .unwrap();
    assert_eq!(fetched.downloads(), 0);
    assert_eq!((cache.peak.get(), cache.open.get()), (1, 0));
}

#[test]
fn snapshots_an_unpinned_commit_for_a_locked_fetch() {
    let fixture = fixture();
    let (rev, time) = (hex::encode(fixture.rev), fixture.time);
    let server = Server::new(fixture.repo);
    let mut send = |request: &Request<'_>| server.respond(request);
    let limits = jdix_store::source::TarballLimits::default();
    let (archive, hash, modified) =
        super::snapshot(&mut send, URL, &rev, false, None, limits, "fetchTree").unwrap();
    assert_eq!(archive.nar().unwrap(), expected_nar());
    assert_eq!(hash, sri(&expected_nar()));
    assert_eq!(modified, time);
    let mut pinned = |rev: &str, hash: Option<&str>| {
        super::snapshot(&mut send, URL, rev, false, hash, limits, "fetchTree")
    };
    let (found, same, _) = pinned(&rev, Some(&hash)).unwrap();
    assert_eq!(found.nar().unwrap(), archive.nar().unwrap());
    assert_eq!(same, hash);
    assert!(pinned(&rev, Some(&sri(b"other"))).is_err());
    assert!(pinned("abc", None).is_err());
}

#[test]
fn fetch_fixed_resolves_commits_tags_and_submodule_policy() {
    for bad in [
        "",
        "HEAD",
        "deadbeef",
        "bad..ref",
        "refs/tags/.hidden",
        "v1\nx",
    ] {
        assert!(super::check_fetchgit_rev(bad).is_err(), "{bad}");
    }
    for good in [
        "0123456789abcdef0123456789abcdef01234567",
        "v0.24.8",
        "refs/tags/v0.24.8",
        "refs/heads/release/1.0",
    ] {
        assert!(super::check_fetchgit_rev(good).is_ok(), "{good}");
    }

    let limits = jdix_store::source::TarballLimits::default();
    let drv = "00000000000000000000000000000000-source.drv";

    // The standard fixture contains a 160000 `vendor` gitlink: allowed as an
    // empty directory when fetchSubmodules = false, refused when true.
    let sub = fixture();
    let rev_hex = hex::encode(sub.rev);
    let sub_hash = sri(&expected_nar());
    let server = Server::new(sub.repo);
    let mut send = |request: &Request<'_>| server.respond(request);
    let archive = super::fetch_fixed(
        &mut send,
        URL,
        &rev_hex,
        false,
        Some(&sub_hash),
        limits,
        drv,
    )
    .unwrap();
    assert_eq!(archive.nar().unwrap(), expected_nar());
    // A commit ID alone identifies its tree.
    let archive = super::fetch_fixed(&mut send, URL, &rev_hex, false, None, limits, drv).unwrap();
    assert_eq!(archive.nar().unwrap(), expected_nar());
    let err = super::fetch_fixed(&mut send, URL, &rev_hex, true, Some(&sub_hash), limits, drv)
        .err()
        .unwrap();
    assert!(
        matches!(&err, BuildError::Unsupported(m) if m.contains(drv) && m.contains("submodules")),
        "{err}"
    );

    // A submodule-free repository succeeds with fetchSubmodules = true across
    // bare tag names (`v0.24.8`), explicit `refs/tags/...`, and 40-hex tag IDs.
    let mut repo = Repo::default();
    let grammar = repo.blob(b"module.exports = grammar({});\n");
    let root = repo.tree(&[("100644", "grammar.js", grammar)]);
    let commit = repo.commit(root, &[], 1_700_000_000);
    let annotated = repo.tag(commit, "commit", "v0.24.8");
    let expected = jdix_store::source::nar_from_files([(
        "grammar.js",
        b"module.exports = grammar({});\n".as_slice(),
        false,
    )])
    .unwrap();
    let pin_hash = sri(&expected);
    let mut server = Server::new(repo);
    server
        .refs
        .insert("refs/tags/v0.24.8".into(), (annotated, Some(commit)));
    for rev in [
        "v0.24.8",
        "refs/tags/v0.24.8",
        &hex::encode(commit),
        &hex::encode(annotated),
    ] {
        let mut send = |request: &Request<'_>| server.respond(request);
        let archive =
            super::fetch_fixed(&mut send, URL, rev, true, Some(&pin_hash), limits, drv).unwrap();
        assert_eq!(archive.nar().unwrap(), expected, "{rev}");
    }

    // A tag does not.
    let mut unexpected = |_: &Request<'_>| -> io::Result<Cursor<Vec<u8>>> { panic!("request") };
    for rev in ["v0.24.8", "refs/tags/v0.24.8"] {
        let error = super::fetch_fixed(&mut unexpected, URL, rev, true, None, limits, drv);
        let error = error.err().unwrap().to_string();
        assert!(error.contains("is not a commit ID"), "{error}");
    }
    // Nor does the ID of its tag object, although that leads to one commit.
    let without_hash = |oid: &Oid| {
        let mut send = |request: &Request<'_>| server.respond(request);
        super::fetch_fixed(&mut send, URL, &hex::encode(oid), true, None, limits, drv)
    };
    let archive = without_hash(&commit).unwrap();
    assert_eq!(archive.nar().unwrap(), expected);
    let error = without_hash(&annotated).err().unwrap().to_string();
    assert!(error.contains("git rev is not a commit"), "{error}");

    // Missing refs and NAR hash mismatches fail closed with BuildError::Fixed.
    let mut send = |request: &Request<'_>| server.respond(request);
    let missing = super::fetch_fixed(&mut send, URL, "v9.9.9", true, Some(&pin_hash), limits, drv)
        .err()
        .unwrap();
    assert!(
        matches!(&missing, BuildError::Fixed { drv: d, reason } if d == drv && reason.contains("requested ref")),
        "{missing}"
    );
    let wrong = sri(b"tampered");
    let mismatch = super::fetch_fixed(&mut send, URL, "v0.24.8", true, Some(&wrong), limits, drv)
        .err()
        .unwrap();
    assert!(
        matches!(&mismatch, BuildError::Fixed { drv: d, reason } if d == drv && reason.contains("mismatch")),
        "{mismatch}"
    );
}

/// `nix-prefetch-git` checks out a tree ID as if a commit held it. nixpkgs
/// pins Julia packages that way.
#[test]
fn fetch_fixed_accepts_a_rev_that_names_a_tree() {
    let limits = jdix_store::source::TarballLimits::default();
    let drv = "00000000000000000000000000000000-source.drv";
    let mut repo = Repo::default();
    let file = repo.blob(b"module Leaf end\n");
    let src = repo.tree(&[("100644", "Leaf.jl", file)]);
    let root = repo.tree(&[("40000", "src", src)]);
    let commit = repo.commit(root, &[], 1_700_000_000);
    let tag_of_tree = repo.tag(root, "tree", "annotated");
    let tag_of_blob = repo.tag(file, "blob", "blob");
    let nar = |name: &str| {
        jdix_store::source::nar_from_files([(name, b"module Leaf end\n".as_slice(), false)])
            .unwrap()
    };
    let (whole, sub) = (nar("src/Leaf.jl"), nar("Leaf.jl"));
    let mut server = Server::new(repo);
    for (name, target) in [
        ("refs/tags/light", (root, None)),
        ("refs/trees/sub", (src, None)),
        ("refs/tags/file", (file, None)),
        ("refs/tags/annotated", (tag_of_tree, Some(root))),
        ("refs/tags/blob", (tag_of_blob, Some(file))),
    ] {
        server.refs.insert(name.into(), target);
    }
    let fetch = |rev: &str, submodules, nar: &[u8]| {
        let mut send = |request: &Request<'_>| server.respond(request);
        super::fetch_fixed(
            &mut send,
            URL,
            rev,
            submodules,
            Some(&sri(nar)),
            limits,
            drv,
        )
    };

    for (rev, expected) in [
        (hex::encode(commit), &whole),
        (hex::encode(root), &whole),
        ("light".into(), &whole),
        (hex::encode(src), &sub),
        ("refs/trees/sub".into(), &sub),
    ] {
        for submodules in [false, true] {
            let archive = fetch(&rev, submodules, expected).unwrap();
            assert_eq!(archive.nar().unwrap(), *expected, "{rev}");
        }
    }

    // The tree ID does not replace the output hash.
    let err = fetch(&hex::encode(root), false, &sub).err().unwrap();
    assert!(err.to_string().contains("mismatch"), "{err}");

    // Without an output hash, only a commit ID will do.
    for (rev, accepted) in [(commit, true), (root, false)] {
        let mut send = |request: &Request<'_>| server.respond(request);
        let rev = hex::encode(rev);
        let archive = super::fetch_fixed(&mut send, URL, &rev, false, None, limits, drv);
        assert_eq!(archive.is_ok(), accepted, "{rev}");
    }

    // `nix-prefetch-git` refuses these too.
    for rev in [
        hex::encode(file),
        hex::encode(tag_of_tree),
        hex::encode(tag_of_blob),
        "file".into(),
        "annotated".into(),
        "blob".into(),
    ] {
        let err = fetch(&rev, false, &whole).err().unwrap();
        assert!(
            matches!(&err, BuildError::Fixed { reason, .. } if reason.contains("not a commit") || reason.contains("not point to a commit")),
            "{rev}: {err}"
        );
    }
}

/// A gitlink always names a commit, so a tree ID there stays refused.
#[test]
fn fetch_fixed_refuses_a_submodule_pinned_to_a_tree() {
    let sub_url = "https://git.example.com/other/sub.git";
    let mut sub = Repo::default();
    let file = sub.blob(b"leaf\n");
    let sub_tree = sub.tree(&[("100644", "leaf", file)]);
    let mut repo = Repo::default();
    let modules =
        repo.blob(format!("[submodule \"sub\"]\n\tpath = sub\n\turl = {sub_url}\n").as_bytes());
    let root = repo.tree(&[
        ("100644", ".gitmodules", modules),
        ("160000", "sub", sub_tree),
    ]);
    let commit = repo.commit(root, &[], 1_700_000_000);
    let (server, sub_server) = (Server::new(repo), Server::new(sub));
    let mut send = |request: &Request<'_>| {
        if request.url.starts_with(sub_url) {
            sub_server.respond_at(sub_url, request)
        } else {
            server.respond(request)
        }
    };
    let err = super::fetch_fixed(
        &mut send,
        URL,
        &hex::encode(commit),
        true,
        Some(&sri(b"")),
        jdix_store::source::TarballLimits::default(),
        "00000000000000000000000000000000-source.drv",
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("not a commit"), "{err}");
}

#[test]
fn fetch_fixed_checks_out_recursive_and_relative_submodules() {
    let drv = "00000000000000000000000000000000-dune-source.drv";
    let limits = jdix_store::source::TarballLimits::default();

    // Innermost submodule (resolved via `./inner.git` relative to `dep.git`).
    let mut inner_repo = Repo::default();
    let inner_file = inner_repo.blob(b"inner-content\n");
    let inner_root = inner_repo.tree(&[("100644", "leaf.txt", inner_file)]);
    let inner_commit = inner_repo.commit(inner_root, &[], 1_700_000_000);

    // Mid-level submodule (resolved via `../dep.git` relative to `URL`), which
    // itself has a nested submodule at `nested/inner`.
    let dep_gitmodules = b"\
[submodule \"nested/inner\"]
\tpath = nested/inner
\turl = ./inner.git
";
    let mut dep_repo = Repo::default();
    let dep_gm = dep_repo.blob(dep_gitmodules);
    let dep_script = dep_repo.blob(b"#!/bin/sh\necho dep\n");
    let nested_dir = dep_repo.tree(&[("160000", "inner", inner_commit)]);
    let dep_root = dep_repo.tree(&[
        ("100644", ".gitmodules", dep_gm),
        ("100755", "run.sh", dep_script),
        ("40000", "nested", nested_dir),
    ]);
    let dep_commit = dep_repo.commit(dep_root, &[], 1_700_000_100);

    // Direct submodule (absolute HTTPS URL).
    let mut direct_repo = Repo::default();
    let direct_file = direct_repo.blob(b"direct-lib\n");
    let direct_root = direct_repo.tree(&[("100644", "lib.ml", direct_file)]);
    let direct_commit = direct_repo.commit(direct_root, &[], 1_700_000_200);

    // Root repository with:
    // - `direct` (absolute HTTPS URL)
    // - `vendor/dep` (relative `../dep.git` URL with its own nested submodule)
    // - `skipped` (`update = none`, stays an empty directory)
    let direct_url = "https://git.example.com/other/direct.git";
    let dep_url = "https://git.example.com/team/dep.git";
    let inner_url = "https://git.example.com/team/dep.git/inner.git";
    let root_gitmodules = format!(
        "[submodule \"direct\"]\n\
         \tpath = direct\n\
         \turl = {direct_url}\n\
         [submodule \"dep\"]\n\
         \tpath = vendor/dep\n\
         \turl = ../dep.git\n\
         [submodule \"skipped\"]\n\
         \tpath = skipped\n\
         \turl = ssh://git@git.example.com/team/skipped.git\n\
         \tupdate = none\n"
    );
    let mut root_repo = Repo::default();
    let root_gm = root_repo.blob(root_gitmodules.as_bytes());
    let root_readme = root_repo.blob(b"hello dune\n");
    let vendor_dir = root_repo.tree(&[("160000", "dep", dep_commit)]);
    let root_tree = root_repo.tree(&[
        ("100644", ".gitmodules", root_gm),
        ("100644", "README.md", root_readme),
        ("160000", "direct", direct_commit),
        ("160000", "skipped", [0xee; 20]),
        ("40000", "vendor", vendor_dir),
    ]);
    let root_commit = root_repo.commit(root_tree, &[], 1_700_000_300);

    let root_server = Server::new(root_repo);
    let direct_server = Server::new(direct_repo);
    let dep_server = Server::new(dep_repo);
    let inner_server = Server::new(inner_repo);
    let route = |request: &Request<'_>| {
        if request.url.starts_with(URL) {
            root_server.respond_at(URL, request)
        } else if request.url.starts_with(direct_url) {
            direct_server.respond_at(direct_url, request)
        } else if request.url.starts_with(inner_url) {
            inner_server.respond_at(inner_url, request)
        } else if request.url.starts_with(dep_url) {
            dep_server.respond_at(dep_url, request)
        } else {
            panic!("unexpected request URL: {}", request.url);
        }
    };

    // Build the expected canonical NAR containing the expanded recursive
    // submodules and empty `skipped` directory.
    let expected_with_submodules = {
        let mut combined = Repo::default();
        let gm = combined.blob(root_gitmodules.as_bytes());
        let readme = combined.blob(b"hello dune\n");
        let direct_b = combined.blob(b"direct-lib\n");
        let direct_t = combined.tree(&[("100644", "lib.ml", direct_b)]);
        let dep_gm_b = combined.blob(dep_gitmodules);
        let dep_sh_b = combined.blob(b"#!/bin/sh\necho dep\n");
        let inner_b = combined.blob(b"inner-content\n");
        let inner_t = combined.tree(&[("100644", "leaf.txt", inner_b)]);
        let nested_t = combined.tree(&[("40000", "inner", inner_t)]);
        let dep_t = combined.tree(&[
            ("100644", ".gitmodules", dep_gm_b),
            ("100755", "run.sh", dep_sh_b),
            ("40000", "nested", nested_t),
        ]);
        let vendor_t = combined.tree(&[("40000", "dep", dep_t)]);
        let empty_t = combined.tree(&[]);
        let full_root = combined.tree(&[
            ("100644", ".gitmodules", gm),
            ("100644", "README.md", readme),
            ("40000", "direct", direct_t),
            ("40000", "skipped", empty_t),
            ("40000", "vendor", vendor_t),
        ]);
        let full_commit = combined.commit(full_root, &[], 0);
        let objects = super::pack::parse(
            &pack(&combined, &combined.snapshot(full_commit), false),
            super::pack::Limits {
                objects: 100,
                inflated: 1 << 20,
            },
        )
        .unwrap();
        super::tree::nar(
            &objects,
            &full_root,
            super::tree::Limits {
                bytes: limits.nar_bytes,
                entries: limits.entries,
            },
        )
        .unwrap()
        .0
    };

    let rev_hex = hex::encode(root_commit);
    let pin = sri(&expected_with_submodules);
    let mut send = route;
    let archive =
        super::fetch_fixed(&mut send, URL, &rev_hex, true, Some(&pin), limits, drv).unwrap();
    assert_eq!(archive.nar().unwrap(), expected_with_submodules);
    assert!(!direct_server.log.borrow().is_empty());
    assert!(!dep_server.log.borrow().is_empty());
    assert!(!inner_server.log.borrow().is_empty());

    // When fetchSubmodules = false, no submodule server is contacted and
    // every gitlink serializes as an empty directory.
    direct_server.log.borrow_mut().clear();
    dep_server.log.borrow_mut().clear();
    inner_server.log.borrow_mut().clear();
    let expected_without = {
        let objects = super::pack::parse(
            &pack(
                &root_server.repo,
                &root_server.repo.snapshot(root_commit),
                false,
            ),
            super::pack::Limits {
                objects: 100,
                inflated: 1 << 20,
            },
        )
        .unwrap();
        super::tree::nar(
            &objects,
            &root_tree,
            super::tree::Limits {
                bytes: limits.nar_bytes,
                entries: limits.entries,
            },
        )
        .unwrap()
        .0
    };
    let pin_without = sri(&expected_without);
    let mut send = route;
    let archive_without = super::fetch_fixed(
        &mut send,
        URL,
        &rev_hex,
        false,
        Some(&pin_without),
        limits,
        drv,
    )
    .unwrap();
    assert_eq!(archive_without.nar().unwrap(), expected_without);
    assert!(direct_server.log.borrow().is_empty());
    assert!(dep_server.log.borrow().is_empty());
    assert!(inner_server.log.borrow().is_empty());

    // Shared entry limit applies across root + expanded submodules.
    let tight = jdix_store::source::TarballLimits {
        entries: 9,
        ..limits
    };
    let mut send = route;
    let over_entries = super::fetch_fixed(&mut send, URL, &rev_hex, true, Some(&pin), tight, drv)
        .err()
        .unwrap();
    assert!(
        matches!(&over_entries, BuildError::Fixed { reason, .. } if reason.contains("entry limit")),
        "{over_entries}"
    );

    // Non-HTTPS submodule URLs fail closed before contacting any transport.
    let mut bad_url_repo = Repo::default();
    let bad_gm = bad_url_repo.blob(b"[submodule \"s\"]\n\tpath = s\n\turl = ext::sh -c evil\n");
    let bad_root = bad_url_repo.tree(&[
        ("100644", ".gitmodules", bad_gm),
        ("160000", "s", direct_commit),
    ]);
    let bad_commit = bad_url_repo.commit(bad_root, &[], 1_700_000_400);
    let bad_server = Server::new(bad_url_repo);
    let mut send = |request: &Request<'_>| bad_server.respond(request);
    let err = super::fetch_fixed(
        &mut send,
        URL,
        &hex::encode(bad_commit),
        true,
        Some(&pin),
        limits,
        drv,
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, BuildError::Unsupported(m) if m.contains("HTTPS")),
        "{err}"
    );
}

#[test]
fn submodule_fetches_share_one_budget() {
    const SUB: &str = "https://sub.example.com/org/sub.git";
    let limits = jdix_store::source::TarballLimits {
        nar_bytes: 4096,
        entries: 16,
    };
    let mut sub_repo = Repo::default();
    let blob = sub_repo.blob(b"s");
    let tree = sub_repo.tree(&[("100644", "s", blob)]);
    let sub_commit = sub_repo.commit(tree, &[], 1_700_000_000);
    let mut sub = Server::new(sub_repo);
    let mut repo = Repo::default();
    let gitmodules =
        repo.blob(format!("[submodule \"s\"]\n\tpath = s\n\turl = {SUB}\n").as_bytes());
    let tree = repo.tree(&[
        ("100644", ".gitmodules", gitmodules),
        ("160000", "s", sub_commit),
    ]);
    let rev = hex::encode(repo.commit(tree, &[], 1_700_000_100));
    let mut root = Server::new(repo);

    let fetch = |root: &Server, sub: &Server, pin: Option<&str>| {
        let mut send = |request: &Request<'_>| {
            if request.url.starts_with(SUB) {
                sub.respond_at(SUB, request)
            } else {
                root.respond(request)
            }
        };
        let snapshot = super::snapshot(&mut send, URL, &rev, true, pin, limits, "git")
            .map(|(_, hash, _)| hash)
            .map_err(BuildError::from);
        let drv = "/nix/store/00000000000000000000000000000000-checkout.drv";
        let fixed =
            pin.map(|pin| super::fetch_fixed(&mut send, URL, &rev, true, Some(pin), limits, drv));
        (snapshot, fixed)
    };
    let pin = fetch(&root, &sub, None).0.unwrap();
    // Each server's pack or advertisement fits alone, but not both.
    for (repeats, padding, reason) in [(2000, 0, "object limit"), (0, 9, "remaining budget")] {
        for (in_root, in_sub) in [(true, false), (false, true), (true, true)] {
            let load = |on: bool| if on { (repeats, padding) } else { (0, 0) };
            (root.repeats, root.padding) = load(in_root);
            (sub.repeats, sub.padding) = load(in_sub);
            let (snapshot, fixed) = fetch(&root, &sub, Some(&pin));
            let fixed = fixed.unwrap().map(drop);
            for result in [snapshot.map(drop), fixed] {
                match result {
                    Ok(()) => assert!(!(in_root && in_sub), "{reason} was not shared"),
                    Err(err) => assert!(
                        in_root && in_sub && err.to_string().contains(reason),
                        "{err}"
                    ),
                }
            }
        }
    }
}

#[test]
fn a_pack_reports_everything_it_consumed() {
    let mut repo = Repo::default();
    let base = repo.blob(b"base");
    let longer = repo.blob(b"base and more");
    let limits = super::pack::Limits {
        objects: 5,
        inflated: 1000,
    };
    // Repeated entries count each time.
    let bytes = pack(&repo, &[base, base, base], false);
    let consumed = super::pack::parse(&bytes, limits).unwrap().consumed();
    assert_eq!((consumed.entries, consumed.inflated), (3, 12));
    // A delta costs its own bytes and those of the object it makes.
    let bytes = pack(&repo, &[base, longer], true);
    let consumed = super::pack::parse(&bytes, limits).unwrap().consumed();
    let delta = delta(b"base", b"base and more").len();
    assert_eq!((consumed.entries, consumed.inflated), (2, 4 + delta + 13));
}

#[test]
fn fetch_fixed_applies_gitattributes_eol_crlf_and_isolates_submodules() {
    let drv = "00000000000000000000000000000000-ocaml-source.drv";
    let limits = jdix_store::source::TarballLimits::default();

    // Submodule 1: no `.gitattributes` of its own. Must NOT inherit the
    // parent repository's `*.cmd eol=crlf` rule.
    let mut plain_sub_repo = Repo::default();
    let plain_sub_cmd = plain_sub_repo.blob(b"@echo off\necho plain\n");
    let plain_sub_root = plain_sub_repo.tree(&[("100644", "run.cmd", plain_sub_cmd)]);
    let plain_sub_commit = plain_sub_repo.commit(plain_sub_root, &[], 1_700_000_000);

    // Submodule 2: defines its own `.gitattributes` converting `*.bat`.
    let mut own_sub_repo = Repo::default();
    let own_sub_attrs = own_sub_repo.blob(b"*.bat eol=crlf\n");
    let own_sub_bat = own_sub_repo.blob(b"set X=1\nexit /b 0\n");
    let own_sub_cmd = own_sub_repo.blob(b"echo stay-lf\n");
    let own_sub_root = own_sub_repo.tree(&[
        ("100644", ".gitattributes", own_sub_attrs),
        ("100644", "build.bat", own_sub_bat),
        ("100644", "stay.cmd", own_sub_cmd),
    ]);
    let own_sub_commit = own_sub_repo.commit(own_sub_root, &[], 1_700_000_050);

    // Root repository with anchored rule (matching ocaml/ocaml), glob rule,
    // `-text`/`binary`/`eol=lf` overrides, and nested `.gitattributes`.
    let plain_sub_url = "https://git.example.com/team/plain-sub.git";
    let own_sub_url = "https://git.example.com/team/own-sub.git";
    let root_gitmodules = format!(
        "[submodule \"plain\"]\n\
         \tpath = sub/plain\n\
         \turl = {plain_sub_url}\n\
         [submodule \"own\"]\n\
         \tpath = sub/own\n\
         \turl = {own_sub_url}\n"
    );
    let root_gitattributes = b"\
# OCaml-style anchored rule
/tools/ci/appveyor/appveyor_build.cmd text eol=crlf
*.cmd eol=crlf
/overrides/notext.cmd -text
/overrides/bin.cmd binary
/overrides/lf.cmd eol=lf
";
    let nested_gitattributes = b"\
/keep_lf.cmd -text
";

    let mut root_repo = Repo::default();
    let gm_blob = root_repo.blob(root_gitmodules.as_bytes());
    let attrs_blob = root_repo.blob(root_gitattributes);
    // Mix of LF and existing CRLF: lone LF converts to CRLF, existing CRLF stays CRLF.
    let appveyor_blob = root_repo.blob(b"@echo off\nset A=1\r\necho done\n");
    let appveyor_dir = root_repo.tree(&[("100644", "appveyor_build.cmd", appveyor_blob)]);
    let ci_dir = root_repo.tree(&[("40000", "appveyor", appveyor_dir)]);
    let tools_dir = root_repo.tree(&[("40000", "ci", ci_dir)]);

    let glob_cmd = root_repo.blob(b"line1\nline2\n");
    let notext_cmd = root_repo.blob(b"stay1\nstay2\n");
    let bin_cmd = root_repo.blob(b"bin1\nbin2\n");
    let lf_cmd = root_repo.blob(b"lf1\nlf2\n");
    let overrides_dir = root_repo.tree(&[
        ("100644", "bin.cmd", bin_cmd),
        ("100644", "lf.cmd", lf_cmd),
        ("100644", "notext.cmd", notext_cmd),
    ]);

    let nested_attrs_blob = root_repo.blob(nested_gitattributes);
    let nested_keep = root_repo.blob(b"nested-lf\n");
    let nested_conv = root_repo.blob(b"nested-crlf\n");
    let nested_dir = root_repo.tree(&[
        ("100644", ".gitattributes", nested_attrs_blob),
        ("100644", "convert.cmd", nested_conv),
        ("100644", "keep_lf.cmd", nested_keep),
    ]);

    let sub_dir = root_repo.tree(&[
        ("160000", "own", own_sub_commit),
        ("160000", "plain", plain_sub_commit),
    ]);

    let root_tree = root_repo.tree(&[
        ("100644", ".gitattributes", attrs_blob),
        ("100644", ".gitmodules", gm_blob),
        ("100644", "glob.cmd", glob_cmd),
        ("40000", "nested", nested_dir),
        ("40000", "overrides", overrides_dir),
        ("40000", "sub", sub_dir),
        ("40000", "tools", tools_dir),
    ]);
    let root_commit = root_repo.commit(root_tree, &[], 1_700_000_100);

    // Build expected NAR directly from a raw tree whose blobs already have
    // the exact post-checkout bytes (matching `git checkout` + `nix-hash`).
    let expected_nar = {
        let mut expected = Repo::default();
        let e_gm = expected.blob(root_gitmodules.as_bytes());
        let e_attrs = expected.blob(root_gitattributes);
        let e_appveyor = expected.blob(b"@echo off\r\nset A=1\r\necho done\r\n");
        let e_appveyor_dir = expected.tree(&[("100644", "appveyor_build.cmd", e_appveyor)]);
        let e_ci_dir = expected.tree(&[("40000", "appveyor", e_appveyor_dir)]);
        let e_tools_dir = expected.tree(&[("40000", "ci", e_ci_dir)]);

        let e_glob = expected.blob(b"line1\r\nline2\r\n");
        let e_notext = expected.blob(b"stay1\nstay2\n");
        let e_bin = expected.blob(b"bin1\nbin2\n");
        let e_lf = expected.blob(b"lf1\nlf2\n");
        let e_overrides = expected.tree(&[
            ("100644", "bin.cmd", e_bin),
            ("100644", "lf.cmd", e_lf),
            ("100644", "notext.cmd", e_notext),
        ]);

        let e_nested_attrs = expected.blob(nested_gitattributes);
        let e_nested_keep = expected.blob(b"nested-lf\n");
        let e_nested_conv = expected.blob(b"nested-crlf\r\n");
        let e_nested = expected.tree(&[
            ("100644", ".gitattributes", e_nested_attrs),
            ("100644", "convert.cmd", e_nested_conv),
            ("100644", "keep_lf.cmd", e_nested_keep),
        ]);

        let e_plain_cmd = expected.blob(b"@echo off\necho plain\n");
        let e_plain_tree = expected.tree(&[("100644", "run.cmd", e_plain_cmd)]);
        let e_own_attrs = expected.blob(b"*.bat eol=crlf\n");
        let e_own_bat = expected.blob(b"set X=1\r\nexit /b 0\r\n");
        let e_own_cmd = expected.blob(b"echo stay-lf\n");
        let e_own_tree = expected.tree(&[
            ("100644", ".gitattributes", e_own_attrs),
            ("100644", "build.bat", e_own_bat),
            ("100644", "stay.cmd", e_own_cmd),
        ]);
        let e_sub = expected.tree(&[
            ("40000", "own", e_own_tree),
            ("40000", "plain", e_plain_tree),
        ]);

        let e_root = expected.tree(&[
            ("100644", ".gitattributes", e_attrs),
            ("100644", ".gitmodules", e_gm),
            ("100644", "glob.cmd", e_glob),
            ("40000", "nested", e_nested),
            ("40000", "overrides", e_overrides),
            ("40000", "sub", e_sub),
            ("40000", "tools", e_tools_dir),
        ]);
        let e_commit = expected.commit(e_root, &[], 0);
        let objects = super::pack::parse(
            &pack(&expected, &expected.snapshot(e_commit), false),
            super::pack::Limits {
                objects: 100,
                inflated: 1 << 20,
            },
        )
        .unwrap();
        super::tree::nar(
            &objects,
            &e_root,
            super::tree::Limits {
                bytes: limits.nar_bytes,
                entries: limits.entries,
            },
        )
        .unwrap()
        .0
    };

    let root_server = Server::new(root_repo);
    let plain_server = Server::new(plain_sub_repo);
    let own_server = Server::new(own_sub_repo);
    let mut send = |request: &Request<'_>| {
        if request.url.starts_with(URL) {
            root_server.respond_at(URL, request)
        } else if request.url.starts_with(plain_sub_url) {
            plain_server.respond_at(plain_sub_url, request)
        } else if request.url.starts_with(own_sub_url) {
            own_server.respond_at(own_sub_url, request)
        } else {
            panic!("unexpected request URL: {}", request.url);
        }
    };

    let rev_hex = hex::encode(root_commit);
    let pin = sri(&expected_nar);
    let archive =
        super::fetch_fixed(&mut send, URL, &rev_hex, true, Some(&pin), limits, drv).unwrap();
    assert_eq!(archive.nar().unwrap(), expected_nar);

    // Non-fetchgit `tree::nar` (flake `fetchTree { type = "git"; }`) leaves raw
    // blob bytes untouched even when `.gitattributes` has `eol=crlf`.
    let raw_objects = super::pack::parse(
        &pack(
            &root_server.repo,
            &root_server.repo.snapshot(root_commit),
            false,
        ),
        super::pack::Limits {
            objects: 100,
            inflated: 1 << 20,
        },
    )
    .unwrap();
    let raw_nar = super::tree::nar(
        &raw_objects,
        &root_tree,
        super::tree::Limits {
            bytes: limits.nar_bytes,
            entries: limits.entries,
        },
    )
    .unwrap()
    .0;
    assert_ne!(raw_nar, expected_nar);
    assert!(
        raw_nar
            .windows(b"line1\nline2\n".len())
            .any(|w| w == b"line1\nline2\n")
    );
}

#[test]
fn leaves_gitlinks_missing_from_gitmodules_empty() {
    let limits = jdix_store::source::TarballLimits::default();
    let listed: &[u8] = b"[submodule \"dep\"]\n\tpath = dep\n\turl = ../dep.git\n";
    let no_url: &[u8] = b"[submodule \"sub\"]\n\tpath = sub\n";
    // The `.gitmodules` file at the root, and one in a directory.
    let cases = [
        (None, None, true),
        (Some(&b""[..]), None, true),
        (Some(listed), None, true),
        (None, Some(listed), true),
        (Some(no_url), None, false),
    ];
    for (root, nested, empty) in cases {
        let mut repo = Repo::default();
        let mut entries = Vec::new();
        if let Some(root) = root {
            entries.push(("100644", ".gitmodules", repo.blob(root)));
        }
        if let Some(nested) = nested {
            let blob = repo.blob(nested);
            entries.push((
                "40000",
                "dir",
                repo.tree(&[("100644", ".gitmodules", blob)]),
            ));
        }
        entries.push(("160000", "sub", [7; 20]));
        let tree = repo.tree(&entries);
        let rev = hex::encode(repo.commit(tree, &[], 1_700_000_000));
        let server = Server::new(repo);
        // Any request for the submodule itself would fail: only `URL` is served.
        let mut send = |request: &Request<'_>| server.respond(request);

        let (plain, plain_hash, _) =
            super::snapshot(&mut send, URL, &rev, false, None, limits, "fetchTree").unwrap();
        let expanded = super::snapshot(&mut send, URL, &rev, true, None, limits, "fetchTree");
        if empty {
            let (expanded, hash, _) = expanded.unwrap();
            assert_eq!(expanded.nar().unwrap(), plain.nar().unwrap());
            assert_eq!(hash, plain_hash);
        } else {
            let error = BuildError::from(expanded.err().unwrap());
            assert!(error.to_string().contains("has no url"), "{error}");
        }

        // `git submodule update` refuses such a gitlink, and so does `fetchgit`.
        let error =
            super::fetch_fixed(&mut send, URL, &rev, true, Some(&plain_hash), limits, "drv")
                .err()
                .unwrap();
        assert!(
            matches!(&error, BuildError::Unsupported(m) if m.contains("git submodules")),
            "{error}"
        );
    }
}

#[test]
fn fetches_locked_git_input_with_recursive_and_relative_submodules() {
    let limits = jdix_store::source::TarballLimits::default();

    // Inner nested submodule at https://git.example.com/team/inner.git.
    let mut inner_repo = Repo::default();
    let inner_file = inner_repo.blob(b"inner-payload\n");
    let inner_tree = inner_repo.tree(&[("100644", "inner.txt", inner_file)]);
    let inner_commit = inner_repo.commit(inner_tree, &[], 1_700_000_010);

    // Mid-level relative submodule at https://git.example.com/team/dep.git
    // (referenced as `../dep.git` from root) with its own nested submodule.
    let mut dep_repo = Repo::default();
    let dep_gm =
        dep_repo.blob(b"[submodule \"inner\"]\n\tpath = nested/inner\n\turl = ../inner.git\n");
    let dep_readme = dep_repo.blob(b"dep-readme\n");
    let dep_nested = dep_repo.tree(&[("160000", "inner", inner_commit)]);
    let dep_tree = dep_repo.tree(&[
        ("100644", ".gitmodules", dep_gm),
        ("100644", "README", dep_readme),
        ("40000", "nested", dep_nested),
    ]);
    let dep_commit = dep_repo.commit(dep_tree, &[], 1_700_000_020);

    // Direct HTTPS submodule at https://sub.example.com/org/direct.git.
    let mut direct_repo = Repo::default();
    let direct_bin = direct_repo.blob(b"#!/bin/sh\necho ok\n");
    let direct_tree = direct_repo.tree(&[("100755", "run.sh", direct_bin)]);
    let direct_commit = direct_repo.commit(direct_tree, &[], 1_700_000_030);

    // Submodule marked `update = none` in `.gitmodules`: Nix still checks it out
    // for a flake input (unlike `fetchgit`'s `git submodule update`).
    let mut opt_repo = Repo::default();
    let opt_file = opt_repo.blob(b"optional-submodule\n");
    let opt_tree = opt_repo.tree(&[("100644", "opt.txt", opt_file)]);
    let opt_commit = opt_repo.commit(opt_tree, &[], 1_700_000_035);

    // Root repo at URL (https://git.example.com/team/lib.git) with 2 commits for revCount = 2.
    let mut root_repo = Repo::default();
    let root_gm = root_repo.blob(
        b"[submodule \"direct\"]\n\
          \tpath = ext/direct\n\
          \turl = https://sub.example.com/org/direct.git\n\
          [submodule \"dep\"]\n\
          \tpath = ext/dep\n\
          \turl = ../dep.git\n\
          [submodule \"opt\"]\n\
          \tpath = ext/opt\n\
          \turl = https://sub.example.com/org/opt.git\n\
          \tupdate = none\n",
    );
    let root_main = root_repo.blob(b"root-content\n");
    let base_tree = root_repo.tree(&[("100644", "main.txt", root_main)]);
    let base_commit = root_repo.commit(base_tree, &[], 1_700_000_040);

    let ext_tree = root_repo.tree(&[
        ("160000", "dep", dep_commit),
        ("160000", "direct", direct_commit),
        ("160000", "opt", opt_commit),
    ]);
    let root_tree = root_repo.tree(&[
        ("100644", ".gitmodules", root_gm),
        ("40000", "ext", ext_tree),
        ("100644", "main.txt", root_main),
    ]);
    let root_time = 1_700_000_050;
    let root_commit = root_repo.commit(root_tree, &[base_commit], root_time);

    // Build expected NAR with submodules expanded.
    let expected_with_submodules = {
        let mut expected = Repo::default();
        let e_inner_file = expected.blob(b"inner-payload\n");
        let e_inner_tree = expected.tree(&[("100644", "inner.txt", e_inner_file)]);
        let e_dep_gm =
            expected.blob(b"[submodule \"inner\"]\n\tpath = nested/inner\n\turl = ../inner.git\n");
        let e_dep_readme = expected.blob(b"dep-readme\n");
        let e_dep_nested = expected.tree(&[("40000", "inner", e_inner_tree)]);
        let e_dep_tree = expected.tree(&[
            ("100644", ".gitmodules", e_dep_gm),
            ("100644", "README", e_dep_readme),
            ("40000", "nested", e_dep_nested),
        ]);
        let e_direct_bin = expected.blob(b"#!/bin/sh\necho ok\n");
        let e_direct_tree = expected.tree(&[("100755", "run.sh", e_direct_bin)]);
        let e_opt_file = expected.blob(b"optional-submodule\n");
        let e_opt_tree = expected.tree(&[("100644", "opt.txt", e_opt_file)]);
        let e_ext = expected.tree(&[
            ("40000", "dep", e_dep_tree),
            ("40000", "direct", e_direct_tree),
            ("40000", "opt", e_opt_tree),
        ]);
        let e_gm = expected.blob(
            b"[submodule \"direct\"]\n\
              \tpath = ext/direct\n\
              \turl = https://sub.example.com/org/direct.git\n\
              [submodule \"dep\"]\n\
              \tpath = ext/dep\n\
              \turl = ../dep.git\n\
              [submodule \"opt\"]\n\
              \tpath = ext/opt\n\
              \turl = https://sub.example.com/org/opt.git\n\
              \tupdate = none\n",
        );
        let e_main = expected.blob(b"root-content\n");
        let e_root = expected.tree(&[
            ("100644", ".gitmodules", e_gm),
            ("40000", "ext", e_ext),
            ("100644", "main.txt", e_main),
        ]);
        let e_commit = expected.commit(e_root, &[], 0);
        let objects = super::pack::parse(
            &pack(&expected, &expected.snapshot(e_commit), false),
            super::pack::Limits {
                objects: 100,
                inflated: 1 << 20,
            },
        )
        .unwrap();
        super::tree::nar(
            &objects,
            &e_root,
            super::tree::Limits {
                bytes: limits.nar_bytes,
                entries: limits.entries,
            },
        )
        .unwrap()
        .0
    };

    // Expected NAR without submodules (gitlinks as empty dirs).
    let expected_without_submodules = {
        let objects = super::pack::parse(
            &pack(&root_repo, &root_repo.snapshot(root_commit), false),
            super::pack::Limits {
                objects: 100,
                inflated: 1 << 20,
            },
        )
        .unwrap();
        super::tree::nar(
            &objects,
            &root_tree,
            super::tree::Limits {
                bytes: limits.nar_bytes,
                entries: limits.entries,
            },
        )
        .unwrap()
        .0
    };
    assert_ne!(expected_with_submodules, expected_without_submodules);

    let root_server = Server::new(root_repo);
    let direct_server = Server::new(direct_repo);
    let opt_server = Server::new(opt_repo);
    let dep_server = Server::new(dep_repo);
    let inner_server = Server::new(inner_repo);
    let direct_url = "https://sub.example.com/org/direct.git";
    let opt_url = "https://sub.example.com/org/opt.git";
    let dep_url = "https://git.example.com/team/dep.git";
    let inner_url = "https://git.example.com/team/inner.git";
    let route = |request: &Request<'_>| {
        if request.url.starts_with(URL) {
            root_server.respond_at(URL, request)
        } else if request.url.starts_with(direct_url) {
            direct_server.respond_at(direct_url, request)
        } else if request.url.starts_with(opt_url) {
            opt_server.respond_at(opt_url, request)
        } else if request.url.starts_with(dep_url) {
            dep_server.respond_at(dep_url, request)
        } else if request.url.starts_with(inner_url) {
            inner_server.respond_at(inner_url, request)
        } else {
            panic!("unexpected request URL: {}", request.url);
        }
    };

    let rev_hex = hex::encode(root_commit);
    let sub_locked = json!({
        "type": "git",
        "url": URL,
        "rev": rev_hex,
        "narHash": sri(&expected_with_submodules),
        "lastModified": root_time,
        "revCount": 2,
        "submodules": true,
    });
    let sub_lock = lock(sub_locked.clone());
    let fetched = FetchedSources::fetch_with(
        &sub_lock,
        digest(&sub_lock),
        &super::super::cache::Disabled,
        route,
    )
    .unwrap();
    assert_eq!(
        fetched.nar("src").unwrap().unwrap(),
        expected_with_submodules
    );
    let info = fetched.git_source_info("src").unwrap();
    assert!(info.submodules);
    assert_eq!(info.last_modified, Some(root_time));
    assert_eq!(info.rev_count, Some(2));
    assert!(!direct_server.log.borrow().is_empty());
    assert!(!opt_server.log.borrow().is_empty());
    assert!(!dep_server.log.borrow().is_empty());
    assert!(!inner_server.log.borrow().is_empty());

    // A lock containing both submodules=true and submodules=false for the same repo/rev
    // must keep their download keys distinct and return each label's exact NAR.
    let no_sub_locked = json!({
        "type": "git",
        "url": URL,
        "rev": rev_hex,
        "narHash": sri(&expected_without_submodules),
        "lastModified": root_time,
        "revCount": 2,
    });
    let both_lock = json!({
        "version": 7,
        "root": "root",
        "nodes": {
            "root": {"inputs": {"with_sub": "with_sub", "without_sub": "without_sub"}},
            "with_sub": {"locked": sub_locked, "original": {"type": "git", "url": URL, "submodules": true}},
            "without_sub": {"locked": no_sub_locked, "original": {"type": "git", "url": URL}},
        }
    })
    .to_string();
    let both = FetchedSources::fetch_with(
        &both_lock,
        digest(&both_lock),
        &super::super::cache::Disabled,
        route,
    )
    .unwrap();
    assert_eq!(both.downloads(), 2);
    assert_eq!(
        both.nar("with_sub").unwrap().unwrap(),
        expected_with_submodules
    );
    assert_eq!(
        both.nar("without_sub").unwrap().unwrap(),
        expected_without_submodules
    );
    assert!(both.git_source_info("with_sub").unwrap().submodules);
    assert!(!both.git_source_info("without_sub").unwrap().submodules);

    // `builtins.fetchGit` checks out the same trees, pinned or not.
    let mut send = route;
    let mut snapshot = |submodules, hash: Option<&str>| {
        super::snapshot(&mut send, URL, &rev_hex, submodules, hash, limits, "git")
    };
    for (submodules, expected) in [
        (true, &expected_with_submodules),
        (false, &expected_without_submodules),
    ] {
        let hash = sri(expected);
        for pin in [None, Some(hash.as_str())] {
            let (archive, found, time) = snapshot(submodules, pin).unwrap();
            assert_eq!(&archive.nar().unwrap()[..], &expected[..]);
            assert_eq!((found, time), (hash.clone(), root_time));
        }
        assert!(snapshot(!submodules, Some(&hash)).is_err());
    }

    // Mismatched narHash, lastModified, and revCount fail closed.
    let mut bad_hash = sub_locked.clone();
    bad_hash["narHash"] = json!(sri(b"wrong"));
    let bad_hash_lock = lock(bad_hash);
    let err = FetchedSources::fetch_with(
        &bad_hash_lock,
        digest(&bad_hash_lock),
        &super::super::cache::Disabled,
        route,
    )
    .err()
    .unwrap();
    assert!(
        err.to_string().contains("source NAR SHA-256 mismatch"),
        "{err}"
    );

    let mut bad_time = sub_locked.clone();
    bad_time["lastModified"] = json!(1);
    let bad_time_lock = lock(bad_time);
    let err = FetchedSources::fetch_with(
        &bad_time_lock,
        digest(&bad_time_lock),
        &super::super::cache::Disabled,
        route,
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("lastModified mismatch"), "{err}");

    let mut bad_count = sub_locked.clone();
    bad_count["revCount"] = json!(99);
    let bad_count_lock = lock(bad_count);
    let err = FetchedSources::fetch_with(
        &bad_count_lock,
        digest(&bad_count_lock),
        &super::super::cache::Disabled,
        route,
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("revCount mismatch"), "{err}");

    // Non-HTTPS and credentialed .gitmodules URLs fail closed before contacting submodule transport.
    for bad_url in [
        "ext::sh -c evil",
        "https://user:secret-token@git.example.com/sub.git",
    ] {
        let mut bad_repo = Repo::default();
        let bad_gm =
            bad_repo.blob(format!("[submodule \"s\"]\n\tpath = s\n\turl = {bad_url}\n").as_bytes());
        let bad_tree = bad_repo.tree(&[
            ("100644", ".gitmodules", bad_gm),
            ("160000", "s", direct_commit),
        ]);
        let bad_commit = bad_repo.commit(bad_tree, &[], root_time);
        let bad_server = Server::new(bad_repo);
        let bad_lock = lock(json!({
            "type": "git",
            "url": URL,
            "rev": hex::encode(bad_commit),
            "narHash": sri(&expected_with_submodules),
            "lastModified": root_time,
            "shallow": true,
            "submodules": true,
        }));
        let err = FetchedSources::fetch_with(
            &bad_lock,
            digest(&bad_lock),
            &super::super::cache::Disabled,
            |request: &Request<'_>| {
                assert!(
                    request.url.starts_with(URL),
                    "unexpected submodule request: {}",
                    request.url
                );
                bad_server.respond_at(URL, request)
            },
        )
        .err()
        .unwrap();
        assert!(
            matches!(&err, BuildError::Unsupported(m) if m.contains("HTTPS")),
            "{bad_url}: {err}"
        );
        assert!(!err.to_string().contains("secret-token"), "{err}");
    }
}

const MOVED: &str = "https://git.example.com/group/moved.git";

/// `server` behind a transport that followed a redirect of the `info/refs`
/// request to `answered`. Every other request must go to `base`.
fn redirecting(
    server: &Server,
    base: &str,
    answered: &str,
    request: &Request<'_>,
) -> io::Result<io::Cursor<Vec<u8>>> {
    match request.final_url {
        Some(final_url) => {
            final_url.set(answered.to_owned()).unwrap();
            server.respond(request)
        }
        None => server.respond_at(base, request),
    }
}

#[test]
fn posts_go_to_the_repository_that_answered() {
    let fixture = fixture();
    let rev = fixture.rev;
    let lock = lock(deep(&fixture));
    let mut server = Server::new(fixture.repo);
    let answered = format!("{MOVED}/info/refs?service=git-upload-pack");
    let fetched = FetchedSources::fetch_with(
        &lock,
        digest(&lock),
        &super::super::cache::Disabled,
        |request| redirecting(&server, MOVED, &answered, request),
    )
    .unwrap();
    assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
    // The GET, the tree and the history.
    assert_eq!(server.log.borrow().len(), 3);

    // fetchgit resolves a tag with one more POST.
    server.refs.insert("refs/tags/v1".into(), (rev, None));
    server.log.borrow_mut().clear();
    let limits = super::TarballLimits {
        nar_bytes: 1 << 20,
        entries: 100,
    };
    let pin = sri(&expected_nar());
    super::fetch_fixed(
        &mut |request: &Request<'_>| redirecting(&server, MOVED, &answered, request),
        URL,
        "v1",
        false,
        Some(&pin),
        limits,
        "source.drv",
    )
    .unwrap();
    assert_eq!(server.log.borrow().len(), 3);
}

#[test]
fn other_redirects_do_not_move_the_posts() {
    let fixture = fixture();
    let lock = lock(shallow(&fixture));
    let server = Server::new(fixture.repo);
    for answered in [
        "https://evil.example.com/team/lib.git/info/refs?service=git-upload-pack",
        "https://git.example.com:8443/team/lib.git/info/refs?service=git-upload-pack",
        "https://git.example.com.evil.org/team/lib.git/info/refs?service=git-upload-pack",
        "http://git.example.com/group/moved.git/info/refs?service=git-upload-pack",
        "https://u:p@git.example.com/group/moved.git/info/refs?service=git-upload-pack",
        "https://git.example.com@evil.example.com/lib.git/info/refs?service=git-upload-pack",
        "https://git.example.com/group/moved.git?x=/info/refs?service=git-upload-pack",
        "https://git.example.com/group/moved.git#/info/refs?service=git-upload-pack",
        "https://git.example.com/group/moved.git/info/refs?service=git-upload-pack&x=1",
        "https://git.example.com/login",
        "",
    ] {
        let fetched = FetchedSources::fetch_with(
            &lock,
            digest(&lock),
            &super::super::cache::Disabled,
            |request| redirecting(&server, URL, answered, request),
        )
        .unwrap_or_else(|err| panic!("{answered}: {err}"));
        assert_eq!(fetched.nar("src").unwrap().unwrap(), expected_nar());
    }
}

#[test]
fn a_redirected_repository_is_still_checked() {
    let fixture = fixture();
    let mut locked = shallow(&fixture);
    locked["narHash"] = json!(sri(b"another tree"));
    let lock = lock(locked);
    let server = Server::new(fixture.repo);
    let answered = format!("{MOVED}/info/refs?service=git-upload-pack");
    let err = FetchedSources::fetch_with(
        &lock,
        digest(&lock),
        &super::super::cache::Disabled,
        |request| redirecting(&server, MOVED, &answered, request),
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
}

/// `.gitmodules` cannot list a path that is not UTF-8, so its gitlink is an
/// empty directory too.
#[test]
fn leaves_gitlinks_with_names_that_are_not_utf8_empty() {
    let limits = jdix_store::source::TarballLimits::default();
    let mut repo = Repo::default();
    let blob = repo.blob(b"[submodule \"dep\"]\n\tpath = dep\n\turl = ../dep.git\n");
    let mut data = b"100644 .gitmodules\0".to_vec();
    data.extend_from_slice(&blob);
    data.extend_from_slice(b"160000 \xff\0");
    data.extend_from_slice(&[7; 20]);
    let tree = repo.add(Kind::Tree, data);
    let rev = hex::encode(repo.commit(tree, &[], 1_700_000_000));
    let server = Server::new(repo);
    let mut send = |request: &Request<'_>| server.respond(request);

    let (plain, plain_hash, _) =
        super::snapshot(&mut send, URL, &rev, false, None, limits, "fetchTree").unwrap();
    let (expanded, hash, _) =
        super::snapshot(&mut send, URL, &rev, true, None, limits, "fetchTree").unwrap();
    assert_eq!(expanded.nar().unwrap(), plain.nar().unwrap());
    assert_eq!(hash, plain_hash);

    let error = super::fetch_fixed(&mut send, URL, &rev, true, Some(&plain_hash), limits, "drv")
        .err()
        .unwrap();
    assert!(error.to_string().contains("not valid UTF-8"), "{error}");
}

// The transport and the server can quote the URL that they were asked for.
#[test]
fn no_error_shows_the_secret_in_the_url_of_a_repository() {
    let url = "https://git.example.com/r.git?private_token=SECRET";
    let refuse = |request: &Request<'_>| -> io::Result<&[u8]> {
        Err(io::Error::other(format!("cannot GET {}", request.url)))
    };
    let error = snapshot(
        &mut { refuse },
        url,
        "0123456789abcdef0123456789abcdef01234567",
        false,
        None,
        TarballLimits::default(),
        url,
    )
    .err()
    .unwrap();
    let error = BuildError::from(error);
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains("SECRET"), "{shown}");
    assert!(shown.contains("https://git.example.com/r.git"), "{shown}");

    let refused = pkt::in_submodule(
        pkt::server_error(format!("no access to {url}").as_bytes()),
        &jdix_core::redact::url(url),
    );
    let failure = remote_failure(url, url, refused);
    let reason = failure.reason().unwrap();
    let error = BuildError::from(failure);
    let shown = format!("{reason} {error} {error:?}");
    assert!(!shown.contains("SECRET"), "{shown}");
}
