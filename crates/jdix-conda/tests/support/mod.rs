use std::io::{Cursor, Write};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

pub fn archive(name: &str, files: &[(&str, &[u8])], modern: bool) -> Vec<u8> {
    custom_archive(name, files, modern, |_, _| {})
}

pub fn custom_archive(
    name: &str,
    files: &[(&str, &[u8])],
    modern: bool,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> Vec<u8> {
    archive_with_links(name, files, &[], modern, edit)
}

pub fn archive_with_links(
    name: &str,
    files: &[(&str, &[u8])],
    links: &[(&str, &str, &[u8])],
    modern: bool,
    edit: impl FnOnce(&mut Value, &mut Value),
) -> Vec<u8> {
    let mut index = json!({
        "name": name,
        "version": "1",
        "build": "0",
        "build_number": 0,
        "subdir": "linux-64",
        "depends": [],
    });
    let (info_files, payload_files): (Vec<_>, Vec<_>) = files
        .iter()
        .copied()
        .partition(|(path, _)| path.starts_with("info/"));
    let entries: Vec<_> = payload_files
        .iter()
        .map(|(path, bytes)| (path, "hardlink", bytes))
        .chain(
            links
                .iter()
                .map(|(path, _, bytes)| (path, "softlink", bytes)),
        )
        .map(|(path, path_type, bytes)| {
            json!({
                "_path": path,
                "path_type": path_type,
                "sha256": hex::encode(Sha256::digest(bytes)),
                "size_in_bytes": bytes.len(),
            })
        })
        .collect();
    let mut paths = json!({"paths_version": 1, "paths": entries});
    edit(&mut index, &mut paths);

    let index = serde_json::to_vec(&index).unwrap();
    let paths = serde_json::to_vec(&paths).unwrap();
    let metadata = [
        ("info/index.json", index.as_slice()),
        ("info/paths.json", paths.as_slice()),
    ];
    let info_files = metadata.into_iter().chain(info_files);

    let mut payload = tar::Builder::new(Vec::new());
    for (path, target, _) in links {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_link_name_literal(target).unwrap();
        header.set_mode(0o777);
        header.set_size(0);
        payload.append_data(&mut header, path, &[][..]).unwrap();
    }
    append_files(&mut payload, payload_files);
    if modern {
        let mut info = tar::Builder::new(Vec::new());
        append_files(&mut info, info_files);
        conda_archive(
            name,
            info.into_inner().unwrap(),
            payload.into_inner().unwrap(),
        )
    } else {
        append_files(&mut payload, info_files);
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
        encoder.write_all(&payload.into_inner().unwrap()).unwrap();
        encoder.finish().unwrap()
    }
}

fn append_files<'a>(
    tar: &mut tar::Builder<Vec<u8>>,
    files: impl IntoIterator<Item = (&'a str, &'a [u8])>,
) {
    for (path, bytes) in files {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_mode(if path.starts_with("bin/") {
            0o755
        } else {
            0o644
        });
        header.set_size(bytes.len() as u64);
        tar.append_data(&mut header, path, bytes).unwrap();
    }
}

fn conda_archive(name: &str, info: Vec<u8>, payload: Vec<u8>) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .last_modified_time(DateTime::default());
    zip.start_file("metadata.json", options).unwrap();
    zip.write_all(br#"{"conda_pkg_format_version":2}"#).unwrap();

    for (component, bytes) in [("info", info), ("pkg", payload)] {
        zip.start_file(format!("{component}-{name}-1-0.tar.zst"), options)
            .unwrap();
        let compressed = zstd::stream::encode_all(bytes.as_slice(), 1).unwrap();
        zip.write_all(&compressed).unwrap();
    }

    zip.finish().unwrap().into_inner()
}
