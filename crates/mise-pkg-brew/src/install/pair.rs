use super::{archive, macho, manifest, prepare_keg, private_dir, publish, supported_host};
use crate::{Bottle, Target, invalid};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Pinned inputs for one planned bottle. Both digests must come from trusted
/// metadata, independently of the supplied archive and OCI index bytes.
#[derive(Clone, Copy)]
pub struct BottleInput<'a> {
    pub bottle: &'a Bottle,
    pub manifest_sha256: &'a str,
    pub manifest: &'a [u8],
    pub archive: &'a [u8],
}

impl BottleInput<'_> {
    pub(super) fn verify(
        self,
        target: Target,
        role: manifest::Role<'_>,
    ) -> io::Result<manifest::Tab> {
        manifest::verify(
            self.bottle,
            self.manifest_sha256,
            self.manifest,
            self.archive,
            target,
            role,
        )
    }
}

/// A private pair for an explicit compiler invocation on the target host.
#[derive(Debug)]
pub struct InstalledPair {
    pub prefix: PathBuf,
    /// Pass via Command::args after the C sources or objects. Requires a
    /// GNU-compatible driver and linker on Linux, and Apple's clang and ld on
    /// macOS. The executable records this absolute prefix as its search path,
    /// so keep the installation in place for its lifetime.
    pub cc_args: Vec<OsString>,
}

/// Install exactly two single-DSO development libraries under one new private
/// prefix, dependency first. The same parent, CPU, glibc, host, revision and
/// trust requirements apply as for [Bottle::install].
///
/// The consumer must declare the precise pinned dependency in its tab and
/// actually require its ELF SONAME, or on macOS load exactly the dependency's
/// Homebrew path, which becomes `@rpath/<file>`. Use the returned arguments
/// for a fresh executable in a clean loader environment. Linking both objects
/// directly makes the executable's search path sufficient without editing
/// shared ELF strings or setting process-wide library paths. This API does not
/// support dlopen, moving the prefix or discovery via pkg-config or CMake.
pub fn install_pair(
    dependency: BottleInput<'_>,
    consumer: BottleInput<'_>,
    target: Target,
    prefix: &Path,
) -> io::Result<InstalledPair> {
    if dependency.bottle.name == consumer.bottle.name
        || prefix.as_os_str().as_encoded_bytes().contains(&b'$')
    {
        return Err(invalid("duplicate formula or loader token in prefix"));
    }
    supported_host(target)?;
    let dep_tab = dependency.verify(target, manifest::Role::Dependency)?;
    let root_tab = consumer.verify(target, manifest::Role::Consumer(dependency.bottle))?;
    publish(prefix, |payload| {
        stage_pair(payload, prefix, dependency, dep_tab, consumer, root_tab)
    })
}

pub(super) fn stage_pair(
    payload: &Path,
    prefix: &Path,
    dependency: BottleInput<'_>,
    dep_tab: manifest::Tab,
    consumer: BottleInput<'_>,
    root_tab: manifest::Tab,
) -> io::Result<InstalledPair> {
    let target = dep_tab.target;
    let lib = payload.join("lib");
    private_dir(&lib)?;
    let dep = stage(payload, dependency, dep_tab, None)?;
    let needed = macho::Needed {
        formula: &dependency.bottle.name,
        version: &dependency.bottle.version,
        leaf: &dep.soname,
    };
    let root = stage(payload, consumer, root_tab, Some(needed))?;
    let opt = payload.join("opt");
    check_headers(
        &opt.join(&consumer.bottle.name).join("include"),
        &opt.join(&dependency.bottle.name).join("include"),
    )?;
    let dir = prefix.join("lib");
    let mut cc_args: Vec<OsString> = vec![
        "-I".into(),
        prefix
            .join("opt")
            .join(&consumer.bottle.name)
            .join("include")
            .into(),
        "-I".into(),
        prefix
            .join("opt")
            .join(&dependency.bottle.name)
            .join("include")
            .into(),
        "-Xlinker".into(),
        "-rpath".into(),
        "-Xlinker".into(),
        dir.clone().into(),
    ];
    let libraries = [dir.join(root.soname).into(), dir.join(dep.soname).into()];
    match target {
        Target::LinuxX86_64 { .. } => {
            cc_args.push("-Wl,--push-state,--no-as-needed".into());
            cc_args.extend(libraries);
            cc_args.push("-Wl,--pop-state".into());
        }
        // ld64 keeps every dylib named on the command line unless asked to
        // strip unused ones, and records each by its @rpath install name.
        Target::MacOsArm64 { .. } => cc_args.extend(libraries),
    }
    Ok(InstalledPair {
        prefix: prefix.to_owned(),
        cc_args,
    })
}

// Ask the staging filesystem about aliases (including case folding and
// normalization). Shared directories are fine, overlapping files are not.
// Extraction has already restricted all links to sibling regular files.
fn check_headers(consumer: &Path, dependency: &Path) -> io::Result<()> {
    let mut pending = vec![(consumer.to_owned(), dependency.to_owned())];
    while let Some((left, right)) = pending.pop() {
        for entry in std::fs::read_dir(left)? {
            let entry = entry?;
            let other = right.join(entry.file_name());
            if !other.try_exists()? {
                continue;
            }
            if !entry.file_type()?.is_dir() || !other.is_dir() {
                return Err(invalid("ambiguous header in bottle pair"));
            }
            pending.push((entry.path(), other));
        }
    }
    Ok(())
}

pub(super) struct Library<'a> {
    /// The ELF SONAME a consumer needs.
    pub needed: Option<&'a str>,
    /// The library a Mach-O consumer must load.
    pub dependency: Option<macho::Needed<'a>>,
    /// The ELF SONAME or Mach-O file name, for the runtime directory.
    pub soname: String,
    pub object: PathBuf,
}

fn stage<'a>(
    payload: &Path,
    input: BottleInput<'_>,
    tab: manifest::Tab,
    dependency: Option<macho::Needed<'a>>,
) -> io::Result<Library<'a>> {
    let keg = prepare_keg(payload, input.bottle)?;
    let mut library = Library {
        needed: dependency.as_ref().map(|d| d.leaf),
        dependency,
        soname: String::new(),
        object: PathBuf::new(),
    };
    archive::extract(
        &payload.join("Cellar"),
        &keg,
        input.archive,
        tab,
        Some(&mut library),
    )?;
    if library.soname.is_empty() {
        return Err(invalid("missing shared library in bottle pair"));
    }
    // Only the two validated names are visible in the runtime directory.
    // hard_link never replaces a previous entry, including case aliases.
    std::fs::hard_link(&library.object, payload.join("lib").join(&library.soname))?;
    Ok(library)
}
