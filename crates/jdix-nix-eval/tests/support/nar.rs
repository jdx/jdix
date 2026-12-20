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
