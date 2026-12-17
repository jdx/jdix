use crate::invalid;
use object::LittleEndian as LE;
use object::macho::{self, MachHeader64};
use object::read::macho::{LoadCommandData, LoadCommandVariant, MachHeader};
use std::io;
use std::ops::Range;
use std::path::Path;

const PLACEHOLDER: &[u8] = b"@@HOMEBREW";

/// Thin images in either byte order, or a small universal directory. Java
/// classes share the universal magic but carry a much larger second word.
pub(super) fn is_macho(bytes: &[u8]) -> bool {
    let word = |at: usize| {
        bytes
            .get(at..at + 4)
            .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
    };
    match word(0) {
        Some(magic) if [macho::MH_MAGIC, macho::MH_MAGIC_64].contains(&magic.swap_bytes()) => true,
        Some(macho::MH_MAGIC | macho::MH_MAGIC_64) => true,
        Some(macho::FAT_MAGIC | macho::FAT_MAGIC_64) => {
            word(4).is_some_and(|n| (1..=8).contains(&n))
        }
        _ => false,
    }
}

// Like the ELF system libraries, these come with every macOS installation.
fn system_library(path: &[u8]) -> bool {
    (path.starts_with(b"/usr/lib/") || path.starts_with(b"/System/Library/"))
        && !path.split(|&b| b == b'/').any(|part| part == b"..")
        && !path.windows(PLACEHOLDER.len()).any(|w| w == PLACEHOLDER)
}

fn library_name(leaf: &str) -> bool {
    leaf.strip_prefix("lib")
        .and_then(|rest| rest.strip_suffix(".dylib"))
        .is_some_and(|stem| {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        })
}

/// The one pinned library a consumer in a pair must load.
pub(super) struct Needed<'a> {
    pub formula: &'a str,
    pub version: &'a str,
    /// The dependency's file name in `lib/`, which is also its install name.
    pub leaf: &'a str,
}

fn homebrew_paths(formula: &str, version: &str, name: &str) -> [String; 2] {
    [
        format!("@@HOMEBREW_PREFIX@@/opt/{formula}/{name}"),
        format!("@@HOMEBREW_CELLAR@@/{formula}/{version}/{name}"),
    ]
}

/// Rewrite an Apple silicon dylib from a bottle so that it no longer names
/// the Homebrew prefix. `name` is its keg-relative path, such as
/// `lib/libz.1.dylib`, and its install name becomes `@rpath/libz.1.dylib`.
/// A consumer in a pair also loads exactly the `needed` dependency, whose
/// Homebrew path becomes `@rpath/<file>` too. Every other library must come
/// with macOS. The new names are always shorter, so no load command moves or
/// grows. Returns the library's file name. The caller must re-sign the file,
/// since the change invalidates its signature.
pub(super) fn relocate(
    bytes: &mut [u8],
    name: &str,
    keg: &Path,
    macos_major: u32,
    needed: Option<&Needed<'_>>,
) -> io::Result<String> {
    let malformed = |err: object::Error| invalid(err.to_string());
    let leaf = name
        .strip_prefix("lib/")
        .filter(|leaf| library_name(leaf))
        .ok_or_else(|| invalid("expected a Mach-O library in lib/"))?;
    let (formula, version) = keg
        .parent()
        .and_then(Path::to_str)
        .zip(keg.file_name().and_then(|v| v.to_str()))
        .ok_or_else(|| invalid("invalid keg"))?;
    if !bytes.starts_with(&macho::MH_MAGIC_64.to_le_bytes()) {
        return Err(invalid("expected a thin little-endian Mach-O image"));
    }
    let header = MachHeader64::<LE>::parse(&*bytes, 0).map_err(malformed)?;
    if header.cputype(LE) != macho::CPU_TYPE_ARM64 || header.filetype(LE) != macho::MH_DYLIB {
        return Err(invalid("expected an arm64 Mach-O dylib"));
    }
    let install_names = homebrew_paths(formula, version, name);
    let dependency_paths =
        needed.map(|n| homebrew_paths(n.formula, n.version, &format!("lib/{}", n.leaf)));
    let mut id: Option<Range<usize>> = None;
    let mut dependency: Option<Range<usize>> = None;
    let mut minos = None;
    for command in header.load_commands(LE, &*bytes, 0).map_err(malformed)? {
        let command = command.map_err(malformed)?;
        match command.variant().map_err(malformed)? {
            LoadCommandVariant::IdDylib(dylib) => {
                let path = command.string(LE, dylib.dylib.name).map_err(malformed)?;
                if id.is_some() || !install_names.iter().any(|n| n.as_bytes() == path) {
                    return Err(invalid("unsupported Mach-O install name"));
                }
                id = Some(field(&command, dylib.dylib.name));
            }
            // Weak, re-exported, lazy and upward links all count as
            // dependencies. Besides the system, load only the pinned library.
            LoadCommandVariant::Dylib(dylib) => {
                let path = command.string(LE, dylib.dylib.name).map_err(malformed)?;
                if command.cmd() != macho::LC_LOAD_DYLIB {
                    return Err(invalid("unexpected Mach-O dependency"));
                }
                if system_library(path) {
                    continue;
                }
                let expected = dependency_paths
                    .as_ref()
                    .is_some_and(|paths| paths.iter().any(|p| p.as_bytes() == path));
                if dependency.is_some() || !expected {
                    return Err(invalid(
                        "Mach-O dependency does not match the pinned library",
                    ));
                }
                dependency = Some(field(&command, dylib.dylib.name));
            }
            LoadCommandVariant::Rpath(_) => {
                return Err(invalid("unsupported Mach-O search path"));
            }
            LoadCommandVariant::BuildVersion(build, _) => {
                if minos.is_some() || build.platform.get(LE) != macho::PLATFORM_MACOS {
                    return Err(invalid("expected one macOS deployment target"));
                }
                minos = Some(build.minos.get(LE).major());
            }
            LoadCommandVariant::VersionMin(version) => {
                if minos.is_some() || command.cmd() != macho::LC_VERSION_MIN_MACOSX {
                    return Err(invalid("expected one macOS deployment target"));
                }
                minos = Some(version.version.get(LE).major());
            }
            _ if matches!(
                command.cmd(),
                macho::LC_LOAD_DYLINKER | macho::LC_DYLD_ENVIRONMENT | macho::LC_MAIN
            ) =>
            {
                return Err(invalid("Mach-O executables are unsupported"));
            }
            _ => {}
        }
    }
    let id = id.ok_or_else(|| invalid("missing Mach-O install name"))?;
    if needed.is_some() && dependency.is_none() {
        return Err(invalid("consumer does not need the declared library"));
    }
    match minos {
        Some(minos) if u32::from(minos) <= macos_major => {}
        Some(_) => return Err(invalid("Mach-O library requires a newer macOS")),
        None => return Err(invalid("missing Mach-O deployment target")),
    }
    let mut rewrites = vec![(id, leaf)];
    if let (Some(range), Some(needed)) = (dependency, needed) {
        rewrites.push((range, needed.leaf));
    }
    rewrites.sort_by_key(|(range, _)| range.start);
    // Check every byte outside the rewritten strings before changing any.
    let has_placeholder = |slice: &[u8]| slice.windows(PLACEHOLDER.len()).any(|w| w == PLACEHOLDER);
    let mut end = 0;
    for (range, _) in &rewrites {
        if has_placeholder(&bytes[end..range.start]) {
            return Err(invalid("unexpected Mach-O placeholder"));
        }
        end = range.end;
    }
    if has_placeholder(&bytes[end..]) {
        return Err(invalid("unexpected Mach-O placeholder"));
    }
    let rewrites: Vec<_> = rewrites
        .into_iter()
        .map(|(range, leaf)| (range, format!("@rpath/{leaf}")))
        .collect();
    if rewrites.iter().any(|(range, new)| new.len() >= range.len()) {
        return Err(invalid("Mach-O library path does not fit"));
    }
    for (range, new) in rewrites {
        let field = &mut bytes[range];
        field.fill(0);
        field[..new.len()].copy_from_slice(new.as_bytes());
    }
    Ok(leaf.to_owned())
}

// A load command string runs from its offset to the end of the command,
// NUL-padded. Load command offsets are header-relative.
fn field(command: &LoadCommandData<'_, LE>, string: macho::LcStr<LE>) -> Range<usize> {
    let start = command.offset() as usize;
    start + string.offset.get(LE) as usize..start + command.cmdsize() as usize
}

/// Replace the signature that relocation invalidated. Apple silicon refuses
/// to map a library whose signature does not match its contents.
#[cfg(target_os = "macos")]
pub(super) fn sign(path: &Path) -> io::Result<()> {
    use std::process::Command;

    for args in [
        &["--force", "--sign", "-", "--timestamp=none"][..],
        &["--verify", "--strict"],
    ] {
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
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub(super) fn sign(_: &Path) -> io::Result<()> {
    Err(unsupported_host())
}

pub(super) fn unsupported_host() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "Apple silicon bottles require ad hoc signing on macOS",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEG: &str = "zlib/1.4";
    const NAME: &str = "lib/libz.1.dylib";
    const ID: &[u8] = b"@@HOMEBREW_PREFIX@@/opt/zlib/lib/libz.1.dylib";

    fn command(cmd: macho::LoadCommandType, body: &[u8], string: Option<&[u8]>) -> Vec<u8> {
        let mut data = cmd.0.to_le_bytes().to_vec();
        data.extend([0; 4]);
        data.extend(body);
        if let Some(string) = string {
            // An LcStr offset at the start of the body points past it.
            let offset = (data.len() as u32).to_le_bytes();
            data[8..12].copy_from_slice(&offset);
            data.extend(string);
            data.push(0);
        }
        data.resize(data.len().next_multiple_of(8), 0);
        let size = (data.len() as u32).to_le_bytes();
        data[4..8].copy_from_slice(&size);
        data
    }

    fn dylib(cmd: macho::LoadCommandType, name: &[u8]) -> Vec<u8> {
        command(cmd, &[0; 16], Some(name))
    }

    fn build_version(minos: u16) -> Vec<u8> {
        let mut body = 1_u32.to_le_bytes().to_vec();
        body.extend((u32::from(minos) << 16).to_le_bytes());
        body.extend((u32::from(minos) << 16).to_le_bytes());
        body.extend(0_u32.to_le_bytes());
        command(macho::LC_BUILD_VERSION, &body, None)
    }

    fn image(filetype: macho::FileType, commands: &[Vec<u8>]) -> Vec<u8> {
        let mut data = macho::MH_MAGIC_64.to_le_bytes().to_vec();
        data.extend(macho::CPU_TYPE_ARM64.0.to_le_bytes());
        data.extend(0_u32.to_le_bytes());
        data.extend(filetype.0.to_le_bytes());
        data.extend((commands.len() as u32).to_le_bytes());
        data.extend((commands.iter().map(Vec::len).sum::<usize>() as u32).to_le_bytes());
        data.extend([0; 8]);
        for command in commands {
            data.extend(command);
        }
        data
    }

    fn library(extra: &[Vec<u8>]) -> Vec<u8> {
        let mut commands = vec![
            dylib(macho::LC_ID_DYLIB, ID),
            dylib(macho::LC_LOAD_DYLIB, b"/usr/lib/libSystem.B.dylib"),
            build_version(15),
        ];
        commands.extend_from_slice(extra);
        image(macho::MH_DYLIB, &commands)
    }

    fn relocate(bytes: &mut [u8]) -> io::Result<String> {
        super::relocate(bytes, NAME, Path::new(KEG), 15, None)
    }

    #[test]
    fn rewrites_the_install_name_in_place() {
        let mut data = library(&[]);
        let original = data.clone();
        relocate(&mut data).unwrap();
        assert_eq!(data.len(), original.len());
        let start = 32 + 24;
        let end = start + ID.len() + 1;
        assert!(data[start..].starts_with(b"@rpath/libz.1.dylib\0"));
        assert!(data[start + 20..end].iter().all(|&b| b == 0));
        assert_eq!(data[..start], original[..start]);
        assert_eq!(data[end..], original[end..]);
        assert!(is_macho(&data));
    }

    #[test]
    fn accepts_a_cellar_install_name() {
        let commands = [
            dylib(
                macho::LC_ID_DYLIB,
                b"@@HOMEBREW_CELLAR@@/zlib/1.4/lib/libz.1.dylib",
            ),
            build_version(11),
        ];
        relocate(&mut image(macho::MH_DYLIB, &commands)).unwrap();
    }

    #[test]
    fn rejects_libraries_it_cannot_relocate_without_changing_them() {
        let cases = [
            // An install name for another file, formula or prefix.
            image(
                macho::MH_DYLIB,
                &[
                    dylib(
                        macho::LC_ID_DYLIB,
                        b"@@HOMEBREW_PREFIX@@/opt/zlib/lib/libz.dylib",
                    ),
                    build_version(15),
                ],
            ),
            image(
                macho::MH_DYLIB,
                &[
                    dylib(
                        macho::LC_ID_DYLIB,
                        b"/opt/homebrew/opt/zlib/lib/libz.1.dylib",
                    ),
                    build_version(15),
                ],
            ),
            // Homebrew dependencies, weak system links and search paths.
            library(&[dylib(
                macho::LC_LOAD_DYLIB,
                b"@@HOMEBREW_PREFIX@@/opt/xz/lib/liblzma.5.dylib",
            )]),
            library(&[dylib(macho::LC_LOAD_DYLIB, b"/usr/lib/../../tmp/x.dylib")]),
            library(&[dylib(macho::LC_LOAD_WEAK_DYLIB, b"/usr/lib/libc++.1.dylib")]),
            library(&[dylib(macho::LC_RPATH, b"@loader_path")]),
            // A second identity or deployment target, or a newer one.
            library(&[dylib(macho::LC_ID_DYLIB, ID)]),
            library(&[build_version(15)]),
            image(
                macho::MH_DYLIB,
                &[dylib(macho::LC_ID_DYLIB, ID), build_version(26)],
            ),
            image(macho::MH_DYLIB, &[dylib(macho::LC_ID_DYLIB, ID)]),
            // Executables and bundles.
            image(
                macho::MH_EXECUTE,
                &[dylib(macho::LC_ID_DYLIB, ID), build_version(15)],
            ),
            library(&[dylib(macho::LC_LOAD_DYLINKER, b"/usr/lib/dyld")]),
        ];
        for mut data in cases {
            let original = data.clone();
            assert!(relocate(&mut data).is_err());
            assert_eq!(data, original);
        }
    }

    #[test]
    fn rejects_placeholders_outside_the_install_name() {
        let mut data = library(&[]);
        data.extend(b"@@HOMEBREW_CELLAR@@");
        assert!(relocate(&mut data).is_err());
    }

    #[test]
    fn rejects_other_architectures_and_universal_images() {
        let mut x86 = library(&[]);
        x86[4..8].copy_from_slice(&macho::CPU_TYPE_X86_64.0.to_le_bytes());
        assert!(relocate(&mut x86).is_err());
        let mut fat = macho::FAT_MAGIC.to_be_bytes().to_vec();
        fat.extend(2_u32.to_be_bytes());
        assert!(is_macho(&fat));
        assert!(relocate(&mut fat).is_err());
    }

    const DEP: Needed<'static> = Needed {
        formula: "xz",
        version: "5.8",
        leaf: "liblzma.5.dylib",
    };

    fn consumer(bytes: &mut [u8]) -> io::Result<String> {
        super::relocate(bytes, NAME, Path::new(KEG), 15, Some(&DEP))
    }

    #[test]
    fn rewrites_the_pinned_dependency_of_a_consumer() {
        for path in [
            &b"@@HOMEBREW_PREFIX@@/opt/xz/lib/liblzma.5.dylib"[..],
            b"@@HOMEBREW_CELLAR@@/xz/5.8/lib/liblzma.5.dylib",
        ] {
            let mut data = library(&[dylib(macho::LC_LOAD_DYLIB, path)]);
            let original = data.clone();
            assert_eq!(consumer(&mut data).unwrap(), "libz.1.dylib");
            assert_eq!(data.len(), original.len());
            let contains = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
            assert!(contains(b"@rpath/libz.1.dylib\0"));
            assert!(contains(b"@rpath/liblzma.5.dylib\0"));
            assert!(contains(b"/usr/lib/libSystem.B.dylib\0"));
            assert!(!contains(b"@@HOMEBREW"));
        }
    }

    #[test]
    fn a_consumer_loads_exactly_its_pinned_dependency() {
        let pinned = || {
            dylib(
                macho::LC_LOAD_DYLIB,
                b"@@HOMEBREW_PREFIX@@/opt/xz/lib/liblzma.5.dylib",
            )
        };
        let cases = [
            // The consumer does not need the dependency at all.
            library(&[]),
            // Another file, formula or version, or a second copy.
            library(&[dylib(
                macho::LC_LOAD_DYLIB,
                b"@@HOMEBREW_PREFIX@@/opt/xz/lib/liblzma.dylib",
            )]),
            library(&[dylib(
                macho::LC_LOAD_DYLIB,
                b"@@HOMEBREW_PREFIX@@/opt/zstd/lib/liblzma.5.dylib",
            )]),
            library(&[dylib(
                macho::LC_LOAD_DYLIB,
                b"@@HOMEBREW_CELLAR@@/xz/5.7/lib/liblzma.5.dylib",
            )]),
            library(&[pinned(), pinned()]),
            // Weakly linked, or alongside another Homebrew library.
            library(&[dylib(
                macho::LC_LOAD_WEAK_DYLIB,
                b"@@HOMEBREW_PREFIX@@/opt/xz/lib/liblzma.5.dylib",
            )]),
            library(&[
                pinned(),
                dylib(
                    macho::LC_LOAD_DYLIB,
                    b"@@HOMEBREW_PREFIX@@/opt/zstd/lib/libzstd.1.dylib",
                ),
            ]),
        ];
        for mut data in cases {
            let original = data.clone();
            assert!(consumer(&mut data).is_err());
            assert_eq!(data, original);
        }
        // Without a pinned dependency, the same link is unexpected.
        let mut data = library(&[pinned()]);
        assert!(relocate(&mut data).is_err());
    }

    #[test]
    fn java_classes_are_not_universal_images() {
        let mut class = macho::FAT_MAGIC.to_be_bytes().to_vec();
        class.extend([0, 0, 0, 52]);
        assert!(!is_macho(&class));
    }
}
