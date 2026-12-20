use super::{elf, macho, manifest::Tab};
use crate::{Target, invalid};
use flate2::bufread::GzDecoder;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::unix::fs::symlink;
use std::path::{Component, Path};
use tar::EntryType;

const MAX_BYTES: u64 = 128 << 20;
const MAX_ENTRIES: usize = 10_000;

const DISCOVERY_DIRS: [&str; 2] = ["lib/cmake", "lib/pkgconfig"];

fn is_discovery_metadata(path: &Path) -> bool {
    DISCOVERY_DIRS.iter().any(|dir| {
        let mut parts = path.iter();
        Path::new(dir).iter().all(|part| {
            parts
                .next()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(part))
        })
    })
}

pub(super) enum Mode<'a, 'b> {
    Single,
    Independent,
    Pair(&'a mut super::pair::Library<'b>),
}

pub(super) fn extract(
    cellar: &Path,
    keg: &Path,
    archive: &[u8],
    mut tab: Tab,
    mode: Mode<'_, '_>,
) -> io::Result<()> {
    super::supported_host(tab.target)?;
    let paired = matches!(mode, Mode::Pair(_));
    let mut leaf = super::pair::Library::default();
    let mut library = match mode {
        Mode::Single => None,
        Mode::Independent => Some(&mut leaf),
        Mode::Pair(library) => Some(library),
    };
    // Consume the gzip trailer (including CRC) and reject extra gzip members.
    let mut decoder = GzDecoder::new(archive);
    let mut bytes = Vec::new();
    decoder
        .by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES || !decoder.into_inner().is_empty() {
        return Err(invalid("oversized bottle or trailing gzip data"));
    }
    let mut tar = tar::Archive::new(bytes.as_slice());
    let mut seen = HashSet::new();
    let mut directories = HashSet::new();
    let mut files = HashSet::new();
    let mut links = HashMap::new();
    let mut end = 0;
    let (formula, version) = keg
        .parent()
        .and_then(Path::to_str)
        .zip(keg.file_name().and_then(|v| v.to_str()))
        .ok_or_else(|| invalid("invalid formula"))?;
    // Both spellings name the keg, which relocation resolves from the file.
    let expected_prefixes = [
        format!("prefix=@@HOMEBREW_PREFIX@@/opt/{formula}"),
        format!("prefix=@@HOMEBREW_CELLAR@@/{formula}/{version}"),
    ];
    let mut has_header = false;
    let mut has_library = false;
    let mut has_pc = false;
    // Raw entries only. No PAX, GNU path extensions, ownership, modes or xattrs.
    for entry in tar.entries()?.raw(true) {
        let entry = entry?;
        let path = entry.path()?.into_owned();
        if !path.starts_with(keg)
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || seen.len() >= MAX_ENTRIES
            || !seen.insert(path.clone())
        {
            return Err(invalid("unexpected or duplicate keg path"));
        }
        let start = entry.raw_file_position() as usize;
        let size = usize::try_from(entry.size()).map_err(|_| invalid("oversized entry"))?;
        let data = bytes
            .get(start..)
            .and_then(|s| s.get(..size))
            .ok_or_else(|| invalid("truncated bottle entry"))?;
        end = (start + size).next_multiple_of(512);
        let output = cellar.join(&path);
        let relative = path
            .strip_prefix(keg)
            .map_err(|_| invalid("invalid keg path"))?;
        let kind = entry.header().entry_type();
        // Pair installs expose headers and directly linked DSOs only. Skip
        // discovery metadata and its aliases together before collecting links.
        if paired
            && is_discovery_metadata(relative)
            && (kind == EntryType::Regular
                || (size == 0 && matches!(kind, EntryType::Directory | EntryType::Symlink)))
        {
            let name = relative
                .to_str()
                .ok_or_else(|| invalid("non-UTF8 bottle path"))?;
            tab.changed_files.remove(name);
            continue;
        }
        // Create each spelling once. If the filesystem aliases two Linux
        // directories, the second exclusive mkdir fails before publication.
        let directory = if kind == EntryType::Directory {
            path.as_path()
        } else {
            path.parent().unwrap()
        };
        let mut current = cellar.to_owned();
        for part in directory {
            current.push(part);
            if directories.insert(current.clone()) {
                super::private_dir(&current)?;
            }
        }
        match kind {
            EntryType::Directory if size == 0 => {}
            EntryType::Regular if !relative.as_os_str().is_empty() => {
                let name = relative
                    .to_str()
                    .ok_or_else(|| invalid("non-UTF8 bottle path"))?;
                let shared = match tab.target {
                    Target::LinuxX86_64 { .. } => data.starts_with(b"\x7fELF"),
                    Target::MacOsArm64 { .. } => macho::is_macho(data),
                };
                if let Some(library) = library.as_deref_mut()
                    && shared
                {
                    if !library.object.as_os_str().is_empty()
                        || relative.parent() != Some(Path::new("lib"))
                    {
                        return Err(invalid("expected one shared library in lib/"));
                    }
                    library.object = output.clone();
                }
                let (content, sign) = relocate(
                    name,
                    data,
                    &mut tab,
                    &expected_prefixes,
                    keg,
                    library.as_deref_mut(),
                )?;
                has_header |= name.starts_with("include/") && !data.is_empty();
                has_library |= relative.parent() == Some(Path::new("lib"))
                    && (name.ends_with(".a") || shared)
                    && !data.is_empty();
                has_pc |= relative.parent() == Some(Path::new("lib/pkgconfig"))
                    && name.ends_with(".pc")
                    && !data.is_empty();
                super::write_private(&output, &content)?;
                if sign {
                    macho::sign(&output)?;
                }
                files.insert(output);
            }
            EntryType::Symlink if size == 0 && !relative.as_os_str().is_empty() => {
                let target = entry
                    .link_name()?
                    .ok_or_else(|| invalid("missing link target"))?
                    .into_owned();
                if target.file_name() != Some(target.as_os_str()) {
                    return Err(invalid("expected a sibling symlink"));
                }
                links.insert(output, target);
            }
            _ => return Err(invalid("unsupported tar entry")),
        }
    }
    if !bytes
        .get(end..)
        .is_some_and(|rest| rest.len() >= 1024 && rest.iter().all(|&b| b == 0))
    {
        return Err(invalid("missing tar terminator or trailing data"));
    }
    if !tab.changed_files.is_empty() || !tab.linkage_files.is_empty() {
        return Err(invalid("missing relocation inputs"));
    }
    if !has_header || !has_library || (!paired && !has_pc) {
        return Err(invalid(
            "expected a development library with pkg-config metadata",
        ));
    }
    // Validate aliases before creating any links. A linker name can point
    // through a SONAME to a versioned file. Bound the work even for cycles.
    for link in links.keys() {
        let mut current = link.clone();
        for _ in 0..16 {
            let Some(target) = links.get(&current) else {
                break;
            };
            current.set_file_name(target);
        }
        if !files.contains(&current) {
            return Err(invalid(
                "expected a short sibling link chain to a regular file",
            ));
        }
    }
    for (link, target) in links {
        symlink(target, link)?;
    }
    // Runtime lookup through this keg must find exactly the object that
    // declared the SONAME. Check only after validating all sibling links.
    if !leaf.object.as_os_str().is_empty()
        && leaf.object.with_file_name(&leaf.soname).canonicalize()? != leaf.object.canonicalize()?
    {
        return Err(invalid("Homebrew library does not match its runtime name"));
    }
    if paired {
        // Also catch filesystem aliases beyond ASCII case folding.
        for dir in DISCOVERY_DIRS {
            if cellar.join(keg).join(dir).try_exists()? {
                return Err(invalid("discovery metadata alias in bottle pair"));
            }
        }
    }
    Ok(())
}

/// Returns the relocated contents and whether they need a new signature.
fn relocate(
    name: &str,
    bytes: &[u8],
    tab: &mut Tab,
    expected_prefixes: &[String],
    keg: &Path,
    pair: Option<&mut super::pair::Library<'_>>,
) -> io::Result<(Vec<u8>, bool)> {
    let mut data = bytes.to_vec();
    if tab.changed_files.remove(name) {
        if Path::new(name).parent() != Some(Path::new("lib/pkgconfig")) || !name.ends_with(".pc") {
            return Err(invalid("unsupported text relocation"));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| invalid("invalid pkg-config file"))?;
        let (prefix, rest) = text
            .split_once('\n')
            .ok_or_else(|| invalid("missing pkg-config prefix"))?;
        if !expected_prefixes.iter().any(|p| p == prefix) {
            return Err(invalid("unsupported pkg-config prefix"));
        }
        data = format!("prefix=${{pcfiledir}}/../..\n{rest}").into_bytes();
    }
    if let Target::MacOsArm64 { major } = tab.target {
        let linked = tab.linkage_files.remove(name);
        if linked || (tab.scan_linkage && macho::is_macho(&data)) {
            let needed = pair
                .as_ref()
                .and_then(|library| library.dependency.as_ref());
            let leaf = macho::relocate(&mut data, name, keg, major, needed)?;
            if let Some(library) = pair {
                library.soname = leaf;
            }
            return Ok((data, true));
        }
        if data
            .windows(b"@@HOMEBREW".len())
            .any(|s| s == b"@@HOMEBREW")
        {
            return Err(invalid("unresolved Homebrew placeholder"));
        }
        if macho::is_macho(&data) {
            return Err(invalid("unlisted Mach-O file"));
        }
        return Ok((data, false));
    }
    if tab.linkage_files.remove(name) || (tab.scan_linkage && data.starts_with(b"\x7fELF")) {
        elf::relocate(&mut data, pair)?;
        return Ok((data, false));
    }
    if data
        .windows(b"@@HOMEBREW".len())
        .any(|s| s == b"@@HOMEBREW")
    {
        return Err(invalid("unresolved Homebrew placeholder"));
    }
    if data.starts_with(b"\x7fELF") {
        if pair.is_none() {
            return Err(invalid("unlisted ELF file"));
        }
        // No placeholders means no search path can be rewritten. Still
        // validate the pair's architecture, SONAME and dependency edge.
        elf::relocate(&mut data, pair)?;
    }
    Ok((data, false))
}
