//! GNU Info files with the directives that hold NUL bytes.

use super::*;
use proptest::prelude::*;

fn info(path: &str, directive: &str) -> Vec<u8> {
    format!(
        "This is gnu.info, produced by makeinfo version 6.8 from gnu.texi.\n\n\x1f\n\
         File: gnu.info,  Node: Top,  Up: (dir)\n\n  {directive}\n\nSee ‘{path}/share/help.txt’.\n\n\
         \x1f\nTag Table:\nNode: Top\x7f67\n\x1f\nEnd Tag Table\n"
    )
    .into_bytes()
}

const IMAGE: &str =
    "\0\x08[image src=\"a.png\" alt=\"say \\\"hi\\\" \\\\\"\n text=\"+-+\n| |\"\0\x08]";
const INDEX: &str = "\0\x08[index\0\x08]\n* Menu:\n";

#[test]
fn info_files_with_images_and_indices_are_relocated() {
    let object = jq().remove(0);
    let objects = std::slice::from_ref(&object);
    let (source, prefix) = (private(), private());
    let root = input(source.path(), &object);
    fs::create_dir_all(&root).unwrap();
    let image = format!("\0\x08[image src=\"{}/a.png\" \0\x08]", object.store_path);
    for (name, directive) in [("a", IMAGE), ("b", INDEX), ("c", &image)] {
        fs::write(root.join(name), info(&object.store_path, directive)).unwrap();
    }
    let report = relocate(source.path(), prefix.path(), prefix.path(), objects).unwrap();
    report.verify_at(prefix.path()).unwrap();
    assert_eq!(report.text_files_changed, 3);
    let root = &report.objects[0].path;
    let local = root.to_str().unwrap();
    for (name, directive) in [("a", IMAGE), ("b", INDEX)] {
        assert_eq!(fs::read(root.join(name)).unwrap(), info(local, directive));
    }
    let image = format!("\0\x08[image src=\"{local}/a.png\" \0\x08]");
    assert_eq!(fs::read(root.join("c")).unwrap(), info(local, &image));
}

#[test]
fn other_nuls_in_info_files_are_refused() {
    let object = jq().remove(0);
    let paths = Paths::new(Path::new("/home/user/.p"), std::slice::from_ref(&object)).unwrap();
    let refused = |mut bytes: Vec<u8>| {
        let error = binary::rewrite(&mut bytes, &paths, &mut Report::default()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unsupported);
    };
    for directive in [
        "\0",
        "\0\x08",
        "\0\x08[index",
        "\0\x08[index \0\x08]",
        "\0\x08[index\0]",
        "\0\x08[table\0\x08]",
        "\0\x08[image",
        "\0\x08[imagesrc=\"a\"\0\x08]",
        "\0\x08[image src=\"a\"alt=\"b\"\0\x08]",
        "\0\x08[image size=\"1\"\0\x08]",
        "\0\x08[image src=\"a\0b\"\0\x08]",
        "\0\x08[image src=\"a\\n\"\0\x08]",
        "\0\x08[image src=\"a\0\x08]",
        "\0\x08[index\0\x08]\0",
    ] {
        refused(info(&object.store_path, directive));
    }
    let good = info(&object.store_path, INDEX);
    refused(good[1..].to_vec());
    refused([&good[..], b"\xff"].concat());
    let nodes = String::from_utf8(good)
        .unwrap()
        .replace("\x1f\nFile", "File");
    refused(nodes.into_bytes());
}

proptest! {
    #[test]
    fn fuzz_damaged_info_files_never_panic_or_resize(
        damage in proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
    ) {
        let object = jq().remove(0);
        let paths = Paths::new(Path::new("/home/user/.p"), std::slice::from_ref(&object)).unwrap();
        let mut bytes = info(&object.store_path, &[IMAGE, INDEX].concat());
        for (at, byte) in damage {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        let original = bytes.clone();
        let _ = binary::rewrite(&mut bytes, &paths, &mut Report::default());
        prop_assert_eq!(bytes.len(), original.len());
        let nuls = |bytes: &[u8]| memchr::memchr_iter(0, bytes).collect::<Vec<_>>();
        prop_assert_eq!(nuls(&bytes), nuls(&original));
    }
}
