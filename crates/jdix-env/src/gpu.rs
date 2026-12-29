//! Mesa GPU driver environment-variable assembly and host detection on Linux.
//!
//! nixpkgs programs look for GPU drivers in `/run/opengl-driver`, which only
//! NixOS provides, and cannot load the host's drivers. These helpers assemble
//! the environment variables and GLX library directory needed for a program to
//! load a verified Mesa package from nixpkgs, while falling back to host
//! drivers for host programs and refusing Mesa outputs that symlink to `/usr`.

use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Environment variable listing EGL vendor library JSON files.
pub const EGL: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
/// Environment variable listing GBM backend directories.
pub const GBM: &str = "GBM_BACKENDS_PATH";
/// Environment variable listing additional Vulkan ICD JSON files.
pub const VULKAN: &str = "VK_ADD_DRIVER_FILES";
/// Environment variable listing legacy DRI driver directories.
pub const DRI: &str = "LIBGL_DRIVERS_PATH";
/// Environment variable extended with the isolated GLX library directory.
pub const LIBRARIES: &str = "LD_LIBRARY_PATH";
/// Mesa's GLX library filename.
pub const GLX_LIBRARY: &str = "libGLX_mesa.so.0";

/// Environment variable assignments for Mesa drivers.
pub type Variables = Vec<(&'static str, OsString)>;

/// What a program needs to find Mesa.
#[derive(Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Drivers {
    /// Variables to set, none of which had a value.
    pub variables: Variables,
    /// A directory to put last in `LD_LIBRARY_PATH`. It holds only Mesa's GLX
    /// library, which no other variable can name.
    pub libraries: Option<PathBuf>,
    /// Variables that already had a value (or were superseded by another
    /// variable) and were therefore left unchanged.
    pub kept: Vec<&'static str>,
}

impl Drivers {
    /// `LD_LIBRARY_PATH` with [Self::libraries] after `current`.
    pub fn library_path(&self, current: Option<&OsStr>) -> Option<OsString> {
        let dir = self.libraries.as_ref()?;
        let mut path = current.unwrap_or_default().to_owned();
        if !path.is_empty() {
            path.push(":");
        }
        path.push(dir);
        Some(path)
    }
}

/// Whether the host has the drivers where nixpkgs programs look, as NixOS
/// does. `host` is the root directory.
pub fn provided(host: &Path) -> bool {
    host.join("run/opengl-driver").exists()
}

/// Whether NVIDIA's own kernel module is loaded, rather than nouveau.
pub fn nvidia(host: &Path) -> bool {
    host.join("proc/driver/nvidia/version").exists() || host.join("sys/module/nvidia").exists()
}

/// Whether the host has a GPU that programs can render with.
pub fn present(host: &Path) -> bool {
    fs::read_dir(host.join("dev/dri")).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
    })
}

/// Assemble Mesa driver variables and the isolated GLX library directory.
///
/// `cache_dir` is the absolute path that holds the generated `glx-<hash>`
/// symlink directory. `mesa` is the absolute path to the realised Mesa store
/// output, `root` is the root containing jdix's store, `host` is the host root
/// directory (typically `/`), and `current` returns the value a variable
/// already has when the program starts.
pub fn drivers(
    cache_dir: &Path,
    mesa: &Path,
    root: &Path,
    host: &Path,
    current: impl Fn(&str) -> Option<OsString>,
) -> io::Result<Drivers> {
    let libraries = glx_directory(cache_dir, mesa, root)?;
    let (variables, kept) = variables(mesa, root, host, current)?;
    Ok(Drivers {
        variables,
        libraries,
        kept,
    })
}

/// A directory with a link to Mesa's GLX library and nothing else, because
/// every program searches `LD_LIBRARY_PATH` first for every library.
///
/// Both `cache_dir` and `mesa` must be absolute paths so neither the generated
/// symlink nor the `LD_LIBRARY_PATH` entry depends on the current working
/// directory. The cache subdirectory name is keyed on the exact path bytes of
/// `mesa/lib/libGLX_mesa.so.0`.
pub fn glx_directory(cache_dir: &Path, mesa: &Path, root: &Path) -> io::Result<Option<PathBuf>> {
    if !cache_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--gpu needs an absolute cache directory, not '{}'",
                cache_dir.display()
            ),
        ));
    }
    if !mesa.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--gpu needs an absolute Mesa path, not '{}'",
                mesa.display()
            ),
        ));
    }
    let library = mesa.join("lib").join(GLX_LIBRARY);
    if has_the_hosts_libraries(mesa, root) || !library.exists() {
        return Ok(None);
    }
    check_own(&library, root)?;
    let dir = cache_dir.join(format!(
        "glx-{}",
        key(library.as_os_str().as_encoded_bytes())
    ));
    if dir.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "--gpu needs a cache directory without ':', not '{}'",
                dir.display()
            ),
        ));
    }
    fs::create_dir_all(&dir)?;
    match std::os::unix::fs::symlink(&library, dir.join(GLX_LIBRARY)) {
        Ok(()) => {}
        // The directory's name says where the link leads.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    Ok(Some(dir))
}

/// The variables that lead to `mesa`, and those left alone because they, or
/// one that would replace them, have a value. The host's drivers come after
/// Mesa's: the host's own programs cannot load Mesa when their glibc is older
/// than its, and go on to the next.
pub fn variables(
    mesa: &Path,
    root: &Path,
    host: &Path,
    current: impl Fn(&str) -> Option<OsString>,
) -> io::Result<(Variables, Vec<&'static str>)> {
    let mut egl = json_files(&mesa.join("share/glvnd/egl_vendor.d"));
    // With `lib` a link to `/usr/lib`, the drivers would be the host's.
    if egl.is_empty() || has_the_hosts_libraries(mesa, root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("--gpu found no EGL driver in {}", mesa.display()),
        ));
    }
    for dir in ["etc/glvnd/egl_vendor.d", "usr/share/glvnd/egl_vendor.d"] {
        egl.extend(json_files(&host.join(dir)));
    }
    let libraries = |name: &str| -> io::Result<Vec<PathBuf>> {
        let own = mesa.join("lib").join(name);
        if !own.is_dir() {
            return Ok(Vec::new());
        }
        check_own(&own, root)?;
        Ok([Some(own), host_libraries(host, name)]
            .into_iter()
            .flatten()
            .collect())
    };
    // Newer releases load every driver from libgallium by its own path.
    let gallium = fs::read_dir(mesa.join("lib"))?.flatten().any(|entry| {
        entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b"libgallium-")
    });
    let dri = if gallium {
        Vec::new()
    } else {
        libraries("dri")?
    };
    let mut set = Vec::new();
    let mut kept = Vec::new();
    for (name, instead, paths) in [
        (EGL, &["__EGL_VENDOR_LIBRARY_DIRS"][..], egl),
        (GBM, &[], libraries("gbm")?),
        // The loader adds these to the host's drivers, unless one of the
        // others replaces the whole list.
        (
            VULKAN,
            &["VK_DRIVER_FILES", "VK_ICD_FILENAMES"],
            json_files(&mesa.join("share/vulkan/icd.d")),
        ),
        (DRI, &[], dri),
    ] {
        if paths.is_empty() {
            continue;
        }
        let taken = std::iter::once(&name)
            .chain(instead)
            .find(|name| current(name).is_some_and(|value| !value.is_empty()));
        if let Some(taken) = taken {
            kept.push(*taken);
            continue;
        }
        let value = std::env::join_paths(paths).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--gpu needs driver paths without ':'",
            )
        })?;
        set.push((name, value));
    }
    Ok((set, kept))
}

fn key(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Whether Mesa's `lib` leads to the libraries of the user's own system, as the links of
/// nixpkgs' `buildFHSEnv` do. Also by way of another package.
fn has_the_hosts_libraries(mesa: &Path, root: &Path) -> bool {
    jdix_core::is_fhs_directory_link(mesa, "lib") || on_the_host(&mesa.join("lib"), root).is_some()
}

/// Where `path` leads if that is in the user's own `/usr`. `root` has jdix's store, which
/// can be in `/usr` itself.
fn on_the_host(path: &Path, root: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    let below = |dir: &Path| dir.canonicalize().is_ok_and(|dir| real.starts_with(dir));
    let host = !below(root)
        && !below(Path::new("/nix/store"))
        && ["", "lib", "lib32", "lib64"]
            .iter()
            .any(|name| below(&Path::new("/usr").join(name)));
    host.then_some(real)
}

/// Refuse a part of Mesa that is a link to the user's own system.
fn check_own(path: &Path, root: &Path) -> io::Result<()> {
    match on_the_host(path, root) {
        Some(real) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "--gpu cannot use this Mesa: '{}' leads to '{}', which is not the package's",
                path.display(),
                real.display()
            ),
        )),
        None => Ok(()),
    }
}

/// The `.json` files in `dir`, sorted, or none without the directory.
fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(OsStr::new("json")))
        .collect();
    files.sort();
    files
}

/// `name` in the host's library directory, where distributions put it.
fn host_libraries(host: &Path, name: &str) -> Option<PathBuf> {
    let multiarch = format!("usr/lib/{}-linux-gnu", std::env::consts::ARCH);
    [multiarch.as_str(), "usr/lib64", "usr/lib"]
        .iter()
        .map(|dir| host.join(dir).join(name))
        .find(|dir| dir.is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "").unwrap();
        }
        dir
    }

    const MESA: &[&str] = &[
        "share/glvnd/egl_vendor.d/50_mesa.json",
        "share/vulkan/icd.d/b.json",
        "share/vulkan/icd.d/a.json",
        "share/vulkan/icd.d/README",
        "lib/gbm/dri_gbm.so",
        "lib/dri/radeonsi_dri.so",
        "lib/libGLX_mesa.so.0",
    ];

    fn set(
        mesa: &Path,
        host: &Path,
        current: &[(&str, &str)],
    ) -> (Vec<(&'static str, String)>, Vec<&'static str>) {
        let (set, kept) = variables(mesa, mesa, host, |name| {
            let found = current.iter().find(|(set, _)| *set == name);
            found.map(|(_, value)| OsString::from(value))
        })
        .unwrap();
        let text = |value: OsString| {
            let value = value.into_string().unwrap();
            value
                .replace(mesa.to_str().unwrap(), "M")
                .replace(host.to_str().unwrap(), "H")
        };
        let set = set.into_iter().map(|(n, v)| (n, text(v))).collect();
        (set, kept)
    }

    #[test]
    fn a_bare_host_gets_only_mesa() {
        let mesa = tree(&[MESA, &["lib/libgallium-26.3.2.so"]].concat());
        let host = tree(&[]);
        let (set, kept) = set(mesa.path(), host.path(), &[]);
        assert_eq!(
            set,
            [
                (EGL, "M/share/glvnd/egl_vendor.d/50_mesa.json".into()),
                (GBM, "M/lib/gbm".into()),
                (
                    VULKAN,
                    "M/share/vulkan/icd.d/a.json:M/share/vulkan/icd.d/b.json".into()
                ),
            ]
        );
        assert!(kept.is_empty());
    }

    #[test]
    fn the_hosts_drivers_come_after_mesa() {
        // Without libgallium, as before Mesa 24.2, drivers need their path.
        let mesa = tree(MESA);
        let arch = std::env::consts::ARCH;
        let host = tree(&[
            "etc/glvnd/egl_vendor.d/10_nvidia.json",
            "usr/share/glvnd/egl_vendor.d/50_mesa.json",
            "usr/share/vulkan/icd.d/radeon.json",
            &format!("usr/lib/{arch}-linux-gnu/gbm/dri_gbm.so"),
            &format!("usr/lib/{arch}-linux-gnu/dri/radeonsi_dri.so"),
            "usr/lib/gbm/dri_gbm.so",
        ]);
        let (set, _) = set(mesa.path(), host.path(), &[]);
        let value = |name| &set.iter().find(|(set, _)| *set == name).unwrap().1;
        assert_eq!(
            value(EGL),
            "M/share/glvnd/egl_vendor.d/50_mesa.json:\
             H/etc/glvnd/egl_vendor.d/10_nvidia.json:\
             H/usr/share/glvnd/egl_vendor.d/50_mesa.json"
        );
        assert_eq!(
            value(GBM),
            &format!("M/lib/gbm:H/usr/lib/{arch}-linux-gnu/gbm")
        );
        assert_eq!(
            value(DRI),
            &format!("M/lib/dri:H/usr/lib/{arch}-linux-gnu/dri")
        );
        // The loader adds the host's Vulkan drivers itself.
        assert!(!value(VULKAN).contains("H/"));
    }

    #[test]
    fn variables_with_a_value_are_kept() {
        let mesa = tree(MESA);
        let host = tree(&[]);
        let (set, kept) = set(
            mesa.path(),
            host.path(),
            &[(GBM, "/mine"), ("VK_DRIVER_FILES", "/icd.json"), (EGL, "")],
        );
        let names: Vec<_> = set.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, [EGL, DRI]);
        assert_eq!(kept, [GBM, "VK_DRIVER_FILES"]);
    }

    #[test]
    fn a_mesa_without_drivers_is_an_error() {
        let mesa = tree(&["lib/libother.so"]);
        let host = tree(&[]);
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
    }

    #[test]
    fn a_link_to_the_hosts_libraries_is_no_mesa() {
        // The second is by way of another link in the package.
        for (lib, lib64) in [("/usr/lib", "/usr/lib64"), ("lib64", "/usr/lib64")] {
            let mesa = tree(&MESA[..1]);
            std::os::unix::fs::symlink(lib, mesa.path().join("lib")).unwrap();
            std::os::unix::fs::symlink(lib64, mesa.path().join("lib64")).unwrap();
            let host = tree(&[]);
            assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
            assert_eq!(
                glx_directory(host.path(), mesa.path(), mesa.path()).unwrap(),
                None
            );
        }
        // By way of another package.
        let other = tree(&[]);
        std::os::unix::fs::symlink("/usr/lib", other.path().join("lib")).unwrap();
        let mesa = tree(&MESA[..1]);
        std::os::unix::fs::symlink(other.path().join("lib"), mesa.path().join("lib")).unwrap();
        let host = tree(&[]);
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_err());
        assert_eq!(
            glx_directory(host.path(), mesa.path(), mesa.path()).unwrap(),
            None
        );
    }

    #[test]
    fn a_part_that_leads_to_the_host_is_refused() {
        let host = tree(&[]);
        let fails = |mesa: &Path, name: &str| {
            let error = variables(mesa, mesa, host.path(), |_| None).unwrap_err();
            let says = format!("/lib/{name}' leads to '/usr");
            assert!(error.to_string().contains(&says), "{error}");
        };
        let glx = [&MESA[..1], &["lib/libgallium-1.so"]].concat();
        for name in ["gbm", "dri"] {
            let mesa = tree(&[MESA[0], "lib/libother.so"]);
            std::os::unix::fs::symlink("/usr/lib", mesa.path().join("lib").join(name)).unwrap();
            fails(mesa.path(), name);
        }
        // Mesa doesn't load anything from an old `dri` next to libgallium.
        let mesa = tree(&glx);
        std::os::unix::fs::symlink("/usr/lib", mesa.path().join("lib/dri")).unwrap();
        assert!(variables(mesa.path(), mesa.path(), host.path(), |_| None).is_ok());

        let mesa = tree(&glx);
        std::os::unix::fs::symlink("/usr/bin/env", mesa.path().join("lib").join(GLX_LIBRARY))
            .unwrap();
        let cache = tree(&[]);
        assert!(glx_directory(cache.path(), mesa.path(), mesa.path()).is_err());
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn only_the_glx_library_goes_on_the_library_path() {
        let mesa = tree(MESA);
        let cache = tree(&[]);
        for _ in 0..2 {
            let dir = glx_directory(cache.path(), mesa.path(), mesa.path())
                .unwrap()
                .unwrap();
            let names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, [GLX_LIBRARY]);
            assert_eq!(
                fs::read_link(dir.join(GLX_LIBRARY)).unwrap(),
                mesa.path().join("lib").join(GLX_LIBRARY)
            );
        }
        let bare = tree(&["lib/libother.so"]);
        assert_eq!(
            glx_directory(cache.path(), bare.path(), bare.path()).unwrap(),
            None
        );

        let drivers = Drivers {
            variables: Vec::new(),
            libraries: Some("/glx".into()),
            kept: Vec::new(),
        };
        let path = |current: Option<&str>| drivers.library_path(current.map(OsStr::new));
        assert_eq!(path(None).unwrap(), "/glx");
        assert_eq!(path(Some("")).unwrap(), "/glx");
        assert_eq!(path(Some("/a:/b")).unwrap(), "/a:/b:/glx");
        assert_eq!(Drivers::default().library_path(None), None);
    }

    #[test]
    fn drivers_assembles_variables_libraries_and_kept() {
        let mesa = tree(MESA);
        let host = tree(&[]);
        let cache = tree(&[]);
        let assembled = drivers(
            cache.path(),
            mesa.path(),
            mesa.path(),
            host.path(),
            |name| (name == GBM).then(|| OsString::from("/custom")),
        )
        .unwrap();
        assert!(assembled.libraries.is_some());
        assert_eq!(assembled.kept, [GBM]);
        assert!(assembled.variables.iter().any(|(name, _)| *name == EGL));
        assert!(!assembled.variables.iter().any(|(name, _)| *name == GBM));
    }

    #[test]
    fn relative_mesa_path_is_rejected_by_glx_directory() {
        let cache = tree(&[]);
        let err =
            glx_directory(cache.path(), Path::new("store/mesa"), Path::new("/store")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0);
    }

    #[test]
    fn relative_cache_dir_is_rejected_by_glx_directory() {
        let mesa = tree(MESA);
        let err = glx_directory(Path::new("cache/gpu"), mesa.path(), mesa.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn key_distinguishes_non_utf8_path_bytes() {
        assert_ne!(
            key(b"/nix/store/mesa-\xfe/lib/libGLX_mesa.so.0"),
            key(b"/nix/store/mesa-\xff/lib/libGLX_mesa.so.0"),
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn distinct_non_utf8_mesa_paths_get_distinct_glx_directories() {
        use std::os::unix::ffi::OsStrExt;

        let base = tree(&[]);
        let cache = tree(&[]);
        let mesa_a = base.path().join(OsStr::from_bytes(b"mesa-\xfe"));
        let mesa_b = base.path().join(OsStr::from_bytes(b"mesa-\xff"));
        for mesa in [&mesa_a, &mesa_b] {
            let lib = mesa.join("lib").join(GLX_LIBRARY);
            fs::create_dir_all(lib.parent().unwrap()).unwrap();
            fs::write(&lib, "").unwrap();
        }
        let dir_a = glx_directory(cache.path(), &mesa_a, base.path())
            .unwrap()
            .unwrap();
        let dir_b = glx_directory(cache.path(), &mesa_b, base.path())
            .unwrap()
            .unwrap();
        assert_ne!(dir_a, dir_b);
        assert_eq!(
            fs::read_link(dir_a.join(GLX_LIBRARY)).unwrap(),
            mesa_a.join("lib").join(GLX_LIBRARY)
        );
        assert_eq!(
            fs::read_link(dir_b.join(GLX_LIBRARY)).unwrap(),
            mesa_b.join("lib").join(GLX_LIBRARY)
        );
    }

    #[test]
    fn hosts_are_told_apart() {
        let bare = tree(&[]);
        assert!(!present(bare.path()) && !provided(bare.path()) && !nvidia(bare.path()));
        // A display without a render node.
        assert!(!present(tree(&["dev/dri/card0"]).path()));
        assert!(present(tree(&["dev/dri/renderD128"]).path()));
        assert!(provided(tree(&["run/opengl-driver/lib/x.so"]).path()));
        assert!(nvidia(tree(&["proc/driver/nvidia/version"]).path()));
        assert!(nvidia(tree(&["sys/module/nvidia/version"]).path()));
        assert!(!nvidia(tree(&["sys/module/nouveau/version"]).path()));
    }
}
