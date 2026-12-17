// SHA-256 SRI pins computed independently for these synthetic NARs.
pub(super) const PIN: &str = "sha256-cA7fGpjNdpdwCtB7xnhK/GnWxzNOUA4zzfnrBxbtNeE=";
pub(super) const LINK_PIN: &str = "sha256-3kqPx8nhd6tT8jwJgG091aRsvl4LgEtwzAO1URIyW5Q=";

pub(super) fn archive() -> Vec<u8> {
    with_flake(b"root")
}

pub(super) fn with_flake(bytes: &[u8]) -> Vec<u8> {
    tree(file(bytes))
}

pub(super) fn linked_flake() -> Vec<u8> {
    tree(symlink(b"data"))
}

fn tree(flake: Vec<u8>) -> Vec<u8> {
    from_entries(&[
        (b"alias", symlink(b"sub")),
        (b"data", file(b"\0\xff")),
        (b"flake.nix", flake),
        (b"link.nix", symlink(b"flake.nix")),
        (
            b"sub",
            directory(&[
                (b"flake.nix", file(b"nested")),
                (b"helper.nix", file(b"helper")),
            ]),
        ),
        (b"unused", file(b"unused")),
    ])
}

pub(super) fn from_entries(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let mut nar = encode(&[b"nix-archive-1"]);
    nar.extend(directory(entries));
    nar
}

pub(super) fn directory(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let mut nar = encode(&[b"(", b"type", b"directory"]);
    for (name, node) in entries {
        push(&mut nar, &[b"entry", b"(", b"name", name, b"node"]);
        nar.extend(node);
        push(&mut nar, &[b")"]);
    }
    push(&mut nar, &[b")"]);
    nar
}

pub(super) fn file(contents: &[u8]) -> Vec<u8> {
    encode(&[b"(", b"type", b"regular", b"contents", contents, b")"])
}

pub(super) fn symlink(target: &[u8]) -> Vec<u8> {
    encode(&[b"(", b"type", b"symlink", b"target", target, b")"])
}

fn encode(tokens: &[&[u8]]) -> Vec<u8> {
    let mut nar = Vec::new();
    push(&mut nar, tokens);
    nar
}

fn push(nar: &mut Vec<u8>, tokens: &[&[u8]]) {
    for token in tokens {
        nar.extend((token.len() as u64).to_le_bytes());
        nar.extend_from_slice(token);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
}
