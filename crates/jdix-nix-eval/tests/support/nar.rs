pub(crate) fn tokens(nar: &mut Vec<u8>, parts: &[&[u8]]) {
    for part in parts {
        nar.extend((part.len() as u64).to_le_bytes());
        nar.extend(*part);
        nar.resize(nar.len().next_multiple_of(8), 0);
    }
}

pub(crate) fn entry(nar: &mut Vec<u8>, name: &str, kind: &[u8]) {
    tokens(
        nar,
        &[
            b"entry",
            b"(",
            b"name",
            name.as_bytes(),
            b"node",
            b"(",
            b"type",
            kind,
        ],
    );
}

pub(crate) fn file(nar: &mut Vec<u8>, name: &str, data: &[u8]) {
    entry(nar, name, b"regular");
    tokens(nar, &[b"contents", data, b")", b")"]);
}

pub(crate) fn link(nar: &mut Vec<u8>, name: &str, target: &[u8]) {
    entry(nar, name, b"symlink");
    tokens(nar, &[b"target", target, b")", b")"]);
}

pub(crate) enum Node<'a> {
    Directory,
    File(&'a str),
    Executable(&'a str),
    Link(&'a str),
}

/// Encode a tree from the path of every entry below its root, in any order.
/// List each directory too.
pub(crate) fn tree(entries: &[(&str, Node<'_>)]) -> Vec<u8> {
    // Comparing components orders `foo/sub` before `foo-bar`.
    let mut entries: Vec<_> = entries
        .iter()
        .map(|(path, node)| (path.split('/').collect::<Vec<_>>(), node))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut nar = Vec::new();
    tokens(&mut nar, &[b"nix-archive-1", b"(", b"type", b"directory"]);
    let mut open = 0;
    for (path, node) in entries {
        let name = path.last().unwrap();
        while open >= path.len() {
            tokens(&mut nar, &[b")", b")"]);
            open -= 1;
        }
        match node {
            Node::Directory => {
                entry(&mut nar, name, b"directory");
                open += 1;
            }
            Node::File(text) => file(&mut nar, name, text.as_bytes()),
            Node::Executable(text) => {
                entry(&mut nar, name, b"regular");
                tokens(
                    &mut nar,
                    &[b"executable", b"", b"contents", text.as_bytes(), b")", b")"],
                );
            }
            Node::Link(target) => link(&mut nar, name, target.as_bytes()),
        }
    }
    for _ in 0..open {
        tokens(&mut nar, &[b")", b")"]);
    }
    tokens(&mut nar, &[b")"]);
    nar
}
