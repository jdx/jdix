use crate::{Report, invalid, paths::Paths, unsupported};
use object::read::elf::{Dyn, FileHeader, ProgramHeader};
use object::read::macho::{LoadCommandVariant, MachHeader};
use object::{LittleEndian, elf, macho};
use std::io;
use std::path::Path;

/// Returns true when the changed file must be signed before publication.
pub fn rewrite(bytes: &mut [u8], paths: &Paths, report: &mut Report) -> io::Result<bool> {
    if !paths.rewrite(bytes)? {
        return Ok(false);
    }
    if bytes.starts_with(b"\x7fELF") {
        check_elf(bytes)?;
        report.elf_files_changed += 1;
    } else if bytes.starts_with(b"\xcf\xfa\xed\xfe") {
        check_macho(bytes).map_err(|e| invalid(e.to_string()))?;
        return Ok(true);
    } else if !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok() {
        report.text_files_changed += 1;
    } else {
        return Err(unsupported(
            "store reference in an unsupported binary format",
        ));
    }
    Ok(false)
}

// Validate the program headers used by the loader even in stripped ELFs
// without a section table. The equal-width rewrite also covers paths outside
// these tables, including the loader's own compiled-in library directories.
fn check_elf(bytes: &[u8]) -> io::Result<()> {
    let malformed = |e: object::Error| invalid(e.to_string());
    if !bytes.starts_with(b"\x7fELF\x02\x01") {
        return Err(unsupported("expected a little-endian 64-bit ELF"));
    }
    let header = elf::FileHeader64::<LittleEndian>::parse(bytes).map_err(malformed)?;
    let endian = LittleEndian;
    let segments = header.program_headers(endian, bytes).map_err(malformed)?;
    if !segments.iter().any(|p| p.p_type(endian) == elf::PT_LOAD) {
        return Err(unsupported("ELF has no loadable segments"));
    }
    for segment in segments {
        segment
            .data(endian, bytes)
            .map_err(|_| invalid("invalid ELF segment range"))?;
        segment.interpreter(endian, bytes).map_err(malformed)?;
        let Some(dynamic) = segment.dynamic(endian, bytes).map_err(malformed)? else {
            continue;
        };
        let end = dynamic
            .iter()
            .position(|d| d.tag(endian) == elf::DT_NULL)
            .ok_or_else(|| invalid("unterminated ELF dynamic table"))?;
        let dynamic = &dynamic[..end];
        if !dynamic.iter().any(|d| d.is_string(endian)) {
            continue;
        }
        let get = |tag| {
            dynamic
                .iter()
                .find(|d| d.tag(endian) == tag)
                .map(|d| d.val(endian))
                .ok_or_else(|| invalid("missing ELF string table"))
        };
        let addr = get(elf::DT_STRTAB)?;
        let size = get(elf::DT_STRSZ)?;
        let table = segments
            .iter()
            .filter(|p| p.p_type(endian) == elf::PT_LOAD)
            .find_map(|p| p.data_range(endian, bytes, addr, size).ok().flatten())
            .ok_or_else(|| invalid("invalid ELF string table range"))?;
        let last_nul =
            memchr::memrchr(0, table).ok_or_else(|| invalid("unterminated ELF string table"))?;
        for entry in dynamic.iter().filter(|d| d.is_string(endian)) {
            if entry.val(endian) > last_nul as u64 {
                return Err(invalid("invalid ELF dynamic string"));
            }
        }
    }
    Ok(())
}

// Keep both entitlement representations for comparison after ad hoc signing.
#[derive(Default, Eq, PartialEq)]
struct Entitlements<'a> {
    xml: Option<&'a [u8]>,
    der: Option<&'a [u8]>,
}

fn check_macho(bytes: &[u8]) -> object::read::Result<Entitlements<'_>> {
    let mut entitlements = Entitlements::default();
    let header = macho::MachHeader64::<LittleEndian>::parse(bytes, 0)?;
    for command in header.load_commands(LittleEndian, bytes, 0)? {
        let command = command?;
        let field = match command.variant()? {
            LoadCommandVariant::Dylib(d) | LoadCommandVariant::IdDylib(d) => d.dylib.name,
            LoadCommandVariant::Rpath(r) => r.path,
            LoadCommandVariant::LoadDylinker(d) | LoadCommandVariant::IdDylinker(d) => d.name,
            LoadCommandVariant::LinkeditData(d) if command.cmd() == macho::LC_CODE_SIGNATURE => {
                for blob in d.code_signature(LittleEndian, bytes)?.blobs() {
                    let blob = blob?;
                    match blob.slot() {
                        macho::CSSLOT_ENTITLEMENTS => entitlements.xml = Some(blob.data()),
                        macho::CSSLOT_DER_ENTITLEMENTS => entitlements.der = Some(blob.data()),
                        _ => {}
                    }
                }
                continue;
            }
            _ => continue,
        };
        command.string(LittleEndian, field)?;
    }
    Ok(entitlements)
}

#[cfg(target_os = "macos")]
pub fn sign(input: &Path, path: &Path) -> io::Result<Vec<u8>> {
    use std::{fs, process::Command};

    // Compare against the original file: the rewrite invalidates its signature
    // and could itself have changed a path embedded in the entitlements.
    let original = fs::read(input)?;
    let before = check_macho(&original).map_err(|e| invalid(e.to_string()))?;
    let mut sign = vec!["--force", "--sign", "-", "--timestamp=none"];
    if before != Entitlements::default() {
        sign.push("--preserve-metadata=entitlements");
    }
    for args in [sign.as_slice(), &["--verify", "--strict"]] {
        let result = Command::new("/usr/bin/codesign")
            .env_clear()
            .args(args)
            .arg(path)
            .output()?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "codesign failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&result.stderr)
            )));
        }
    }
    let signed = fs::read(path)?;
    let after = check_macho(&signed).map_err(|e| invalid(e.to_string()))?;
    if before != after {
        return Err(invalid(format!(
            "codesign changed entitlements for {}",
            path.display()
        )));
    }
    Ok(signed)
}

#[cfg(not(target_os = "macos"))]
pub fn sign(_: &Path, _: &Path) -> io::Result<Vec<u8>> {
    Err(unsupported(
        "changed Mach-O files require macOS ad hoc signing",
    ))
}
