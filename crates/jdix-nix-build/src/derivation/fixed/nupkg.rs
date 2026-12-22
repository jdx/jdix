//! The `postFetch` of nixpkgs' `fetchNupkg`, which removes the signature that
//! nuget.org adds to each package (a ZIP archive) with `zip -d`.

use super::tar::invalid;
use super::{STORE, check_name};
use std::io;

const SIGNATURE: &[u8] = b".signature.p7s";
/// Sizes of the fixed parts of a local header, a central header and the end
/// record.
const LOCAL: usize = 30;
const CENTRAL: usize = 46;
const END: usize = 22;

/// Whether `script` is exactly nixpkgs' script with some `zip` 3.0.
pub(super) fn is_unsign(script: &str) -> bool {
    script
        .strip_prefix("mv $downloadedFile file.zip\n")
        .and_then(|rest| rest.strip_prefix(STORE))
        .and_then(|rest| {
            rest.strip_suffix("/bin/zip -d file.zip \".signature.p7s\"\nmv file.zip $out\n")
        })
        .is_some_and(|name| name.ends_with("-zip-3.0") && check_name(name).is_ok())
}

struct Entry<'a> {
    offset: usize,
    name: &'a [u8],
    /// The whole central header.
    header: &'a [u8],
}

/// `archive` without its signature, the way `zip -d` writes it: the other
/// entries are copied as they are, and their central headers get the new
/// offsets. Like `zip`, fail if there is no signature. ZIP64 archives, comments
/// and data outside the entries are not supported.
pub(super) fn unsign(archive: &[u8]) -> io::Result<Vec<u8>> {
    let bad = || invalid("unsupported NuGet package layout");
    let word =
        |bytes: &[u8], at: usize| usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    let long = |bytes: &[u8], at: usize| word(bytes, at) | word(bytes, at + 2) << 16;

    let footer = archive.len().checked_sub(END).ok_or_else(bad)?;
    let end = &archive[footer..];
    let (count, size, start) = (word(end, 10), long(end, 12), long(end, 16));
    if !end.starts_with(b"PK\x05\x06\0\0\0\0")
        || word(end, 8) != count
        || end[20..] != [0; 2]
        || start.checked_add(size) != Some(footer)
    {
        return Err(bad());
    }
    let mut entries = Vec::new();
    let mut rest = &archive[start..footer];
    while !rest.is_empty() {
        if rest.len() < CENTRAL || !rest.starts_with(b"PK\x01\x02") {
            return Err(bad());
        }
        let name = CENTRAL + word(rest, 28);
        let len = name + word(rest, 30) + word(rest, 32);
        let (header, tail) = rest.split_at_checked(len).ok_or_else(bad)?;
        entries.push(Entry {
            offset: long(header, 42),
            name: &header[CENTRAL..name],
            header,
        });
        rest = tail;
    }
    if entries.len() != count {
        return Err(bad());
    }
    match entries.iter().filter(|e| e.name == SIGNATURE).count() {
        1 if count > 1 => {}
        0 => return Err(invalid("the NuGet package has no signature")),
        _ => return Err(bad()),
    }
    entries.sort_by_key(|entry| entry.offset);
    if entries[0].offset != 0 {
        return Err(bad());
    }

    let mut out = Vec::with_capacity(archive.len());
    let mut central = Vec::with_capacity(size);
    for (index, entry) in entries.iter().enumerate() {
        let next = entries.get(index + 1).map_or(start, |next| next.offset);
        let local = archive.get(entry.offset..next).ok_or_else(bad)?;
        if local.len() < LOCAL
            || !local.starts_with(b"PK\x03\x04")
            || word(local, 26) != entry.name.len()
            || !local[LOCAL..].starts_with(entry.name)
        {
            return Err(bad());
        }
        if entry.name != SIGNATURE {
            central.extend_from_slice(&entry.header[..42]);
            central.extend_from_slice(&u32::try_from(out.len()).map_err(|_| bad())?.to_le_bytes());
            central.extend_from_slice(&entry.header[CENTRAL..]);
            out.extend_from_slice(local);
        }
    }
    let offset = u32::try_from(out.len()).map_err(|_| bad())?;
    let size = u32::try_from(central.len()).map_err(|_| bad())?;
    let count = u16::try_from(count - 1).map_err(|_| bad())?.to_le_bytes();
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&count);
    out.extend_from_slice(&count);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&[0; 2]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_the_nixpkgs_script() {
        let script = |zip: &str, tail: &str| {
            format!(
                "mv $downloadedFile file.zip\n{zip}/bin/zip -d file.zip \".signature.p7s\"\nmv file.zip $out\n{tail}"
            )
        };
        let zip = "/nix/store/11111111111111111111111111111111-zip-3.0";
        assert!(is_unsign(&script(zip, "")));
        for other in [
            script(zip, "rm $out\n"),
            script(zip, "").replace(".signature.p7s", "lib/*"),
            script(zip, "").replace("-d file.zip", "-9 -d file.zip"),
            script("/nix/store/11111111111111111111111111111111-zip-3.1", ""),
            script(
                "/nix/store/11111111111111111111111111111111-a;b-zip-3.0",
                "",
            ),
            script(
                "/nix/store/11111111111111111111111111111111-a/../x-zip-3.0",
                "",
            ),
            script("/usr", ""),
        ] {
            assert!(!is_unsign(&other), "{other}");
        }
    }
}
