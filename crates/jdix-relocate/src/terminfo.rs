//! Narrow subset of https://invisible-island.net/ncurses/man/term.5.html.
//! Only classic 16-bit records with packed, non-overlapping strings.
use crate::{paths::Paths, unsupported};
use memchr::memmem;
use std::{fs, io, path::Path};

const STORE: &[u8] = b"/nix/store/";
const INIT_FILE: usize = 51;
const RESET_FILE: usize = 125;
const ALIAS_PAD: &[u8] = b"////////";

pub fn candidate(input: &Path, bytes: &[u8]) -> bool {
    is_record(input, bytes) && memmem::find(bytes, STORE).is_some()
}

/// Whether `input` is where terminfo records are and starts like one.
pub fn is_record(input: &Path, head: &[u8]) -> bool {
    head.starts_with(&0x011au16.to_le_bytes())
        && input
            .ancestors()
            .nth(2)
            .is_some_and(|p| p.ends_with("share/terminfo"))
}

/// `source` is the object's declared store path. The tree's own directory
/// name need not match it.
pub fn rewrite(input: &Path, bytes: &mut [u8], paths: &Paths, source: &str) -> io::Result<()> {
    let bad = || unsupported("unsupported terminfo record or tabset path");
    let root = input.ancestors().nth(4).ok_or_else(bad)?;
    let target = paths
        .by_source
        .get(source)
        .ok_or_else(bad)?
        .as_os_str()
        .as_encoded_bytes();
    let fields = parse(bytes, source.as_bytes()).ok_or_else(bad)?;
    if target.len() != source.len() || !root.join("share/tabset").symlink_metadata()?.is_dir() {
        return Err(bad());
    }
    for (_, file) in &fields {
        let meta = fs::symlink_metadata(root.join("share/tabset").join(file))?;
        if !meta.is_file() {
            return Err(bad());
        }
    }
    for (start, _) in fields {
        bytes[start..start + source.len()].copy_from_slice(target);
    }
    Ok(())
}

fn word(input: &mut &[u8]) -> Option<usize> {
    Some(u16::from_le_bytes(input.split_off(..2)?.try_into().ok()?) as usize)
}

fn align(input: &mut &[u8], odd: bool) -> Option<()> {
    if odd && input.split_off_first()? != &0 {
        return None;
    }
    Some(())
}

fn string<'a>(table: &mut &'a [u8]) -> Option<&'a [u8]> {
    let end = memchr::memchr(0, table)?;
    let value = table.split_off(..end)?;
    table.split_off_first()?;
    Some(value)
}

fn parse(bytes: &[u8], source: &[u8]) -> Option<Vec<(usize, String)>> {
    let mut input = bytes;
    if bytes.len() > 4096 || word(&mut input)? != 0x011a {
        return None;
    }
    let names = word(&mut input)?;
    let bools = word(&mut input)?;
    let nums = word(&mut input)?;
    let strings = word(&mut input)?;
    let size = word(&mut input)?;
    if !(2..=512).contains(&names) || bools > 44 || nums > 39 || strings > 414 {
        return None;
    }
    let names_bytes = input.split_off(..names)?.strip_suffix(&[0])?;
    if names_bytes.contains(&0)
        || input
            .split_off(..bools)?
            .iter()
            .any(|v| !matches!(v, 0 | 1 | 254 | 255))
    {
        return None;
    }
    align(&mut input, (names + bools) % 2 != 0)?;
    input.split_off(..nums * 2)?;
    let mut offsets = input.split_off(..strings * 2)?;
    let base = bytes.len() - input.len();
    let mut table = input.split_off(..size)?;
    let mut fields = Vec::new();
    for slot in 0..strings {
        let offset = word(&mut offsets)?;
        if matches!(offset, 0xffff | 0xfffe) {
            continue;
        }
        // Require every string to begin immediately after the previous NUL.
        // An alias into a path would mutate another capability.
        if offset != size - table.len() {
            return None;
        }
        let value = string(&mut table)?;
        if memmem::find(value, STORE).is_some() {
            if !matches!(slot, INIT_FILE | RESET_FILE) {
                return None;
            }
            // A macOS build restores the object's canonical spelling as
            // eight extra slashes before it (see `restore_store`).
            let pad = match value.strip_prefix(ALIAS_PAD) {
                Some(rest) if rest.starts_with(source) => ALIAS_PAD.len(),
                _ => 0,
            };
            let file = value[pad..]
                .strip_prefix(source)?
                .strip_prefix(b"/share/tabset/")?;
            if !matches!(file, b"std" | b"stdcrt" | b"vt100" | b"vt300") {
                return None;
            }
            fields.push((
                base + offset + pad,
                std::str::from_utf8(file).ok()?.to_owned(),
            ));
        }
    }
    if !table.is_empty()
        || fields.is_empty()
        || fields.len() != memmem::find_iter(bytes, STORE).count()
    {
        return None;
    }
    if !input.is_empty() {
        align(&mut input, size % 2 != 0)?;
        extension(input)?;
    }
    Some(fields)
}

// Accept only boolean and string extensions with all values present.
// Extended names have their own offset origin after the last value.
fn extension(mut input: &[u8]) -> Option<()> {
    let bools = word(&mut input)?;
    let nums = word(&mut input)?;
    let strings = word(&mut input)?;
    let count = word(&mut input)?;
    let size = word(&mut input)?;
    if nums != 0 || !(1..=32).contains(&count) || count != bools + 2 * strings {
        return None;
    }
    if input.split_off(..bools)?.iter().any(|v| *v > 1) {
        return None;
    }
    align(&mut input, bools % 2 != 0)?;
    let mut offsets = input.split_off(..count * 2)?;
    if input.len() != size {
        return None;
    }
    let mut base = size;
    for i in 0..count {
        if i == strings {
            base = input.len();
        }
        if word(&mut offsets)? != base - input.len() {
            return None;
        }
        let value = string(&mut input)?;
        if i >= strings && (value.is_empty() || !value.iter().all(u8::is_ascii_alphanumeric)) {
            return None;
        }
    }
    input.is_empty().then_some(())
}
