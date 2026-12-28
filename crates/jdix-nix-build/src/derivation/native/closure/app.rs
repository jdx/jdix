use super::{STORE, lookup, output};
use crate::derivation::check_name;
use crate::{BuildError, ResolvedInstallable, paths};
use BuildError::Invalid;
use jdix_relocate::Report;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// An app's named output and program within that output. The caller
/// authenticates the evaluated selection and the relocation report.
/// Resolving a path never runs the program or grants permission to do so.
#[derive(Debug)]
pub struct AppProgram<'a> {
    output: &'a str,
    store_path: &'a str,
    relative: Option<&'a str>,
    #[cfg(target_os = "linux")]
    pub(crate) imported_outputs: &'a std::collections::BTreeMap<String, String>,
}

impl<'a> AppProgram<'a> {
    /// Supply the unmodified result of [crate::LocalFlake::resolve_installable]
    /// or [crate::FetchedSources::resolve_installable] for an app. Match the
    /// program to exactly one output of the root derivation, including when
    /// the output itself is an executable file.
    pub fn new(resolved: &'a ResolvedInstallable) -> Result<Self, BuildError> {
        let program = resolved
            .program
            .as_deref()
            .and_then(|p| p.strip_prefix(STORE))
            .ok_or_else(|| Invalid("expected a flake app store path".into()))?;
        let (object, relative) = match program.split_once('/') {
            Some((object, suffix)) => {
                if suffix.contains('\0') || suffix.split('/').any(|s| matches!(s, "" | "." | ".."))
                {
                    return Err(Invalid("invalid app program path".into()));
                }
                (object, Some(suffix))
            }
            None => (program, None),
        };
        check_name(object)?;
        let closure = &resolved.closure;
        let drv = closure
            .drv_path
            .strip_prefix(STORE)
            .ok_or_else(|| Invalid("expected a full app derivation path".into()))?;
        check_name(drv)?;
        let root = lookup(closure, drv)?;
        if !drv.ends_with(".drv") || root.json["version"] != 4 {
            return Err(Invalid("expected a v4 app derivation".into()));
        }
        let mut matches = root
            .outputs
            .iter()
            .filter(|(_, path)| path.strip_prefix(STORE) == Some(object));
        let (name, store_path) = matches
            .next()
            .ok_or_else(|| Invalid("app program is outside the selected outputs".into()))?;
        if matches.next().is_some() || name.is_empty() {
            return Err(Invalid("expected one named app output".into()));
        }
        output(root, drv, name)?;
        Ok(Self {
            output: name,
            store_path,
            relative,
            #[cfg(target_os = "linux")]
            imported_outputs: &closure.imported_outputs,
        })
    }

    /// Use this output name with the evaluated closure for
    /// [crate::ClosurePlan::substitute] or offline replay.
    pub fn output(&self) -> &'a str {
        self.output
    }

    /// The full store path of the app's selected output.
    pub fn store_path(&self) -> &'a str {
        self.store_path
    }

    /// The program's path within the output. Returns `None` when the output
    /// itself is the executable file.
    pub fn relative_executable(&self) -> Option<&'a Path> {
        self.relative.map(Path::new)
    }

    /// Locate the program after relocation at its final private prefix.
    /// Supply the trusted report returned by substitution, replay or
    /// [crate::ClosureReport::relocation]. Hold exclusive access while
    /// checking and keep the closure immutable for the lifetime of the path.
    ///
    /// Recheck all reported trees and confine every symlink hop to those
    /// objects. Preserve the declared filename for programs that use `argv[0]`.
    pub fn path(&self, report: &Report, prefix: &Path) -> Result<PathBuf, BuildError> {
        self.locate(report, &[], || report.verify_at(prefix))
    }

    /// [Self::path] for a program that [crate::LocalPackage::relocate_beside]
    /// relocated. The caller has just checked or written the shared objects.
    pub fn path_beside(
        &self,
        report: &Report,
        shared: &jdix_relocate::SharedObjects,
        prefix: &Path,
    ) -> Result<PathBuf, BuildError> {
        let roots: Vec<_> = shared.objects().map(|(_, path)| path.to_owned()).collect();
        self.locate(report, &roots, || shared.verify_at(report, prefix))
    }

    fn locate(
        &self,
        report: &Report,
        shared: &[PathBuf],
        verify: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<PathBuf, BuildError> {
        let root = report
            .objects
            .first()
            .filter(|root| root.source.store_path == self.store_path)
            .ok_or_else(|| Invalid("relocation does not match selected app output".into()))?;
        verify()?;
        // Say more than that the program is outside the closure.
        if let Some((folder, _)) = self.relative.and_then(|path| path.split_once('/'))
            && jdix_core::is_fhs_directory_link(&root.path, folder)
        {
            return Err(Invalid(format!(
                "the package's {folder} leads to /usr, and jdix starts nothing from there"
            )));
        }
        let mut path = root.path.clone();
        if let Some(relative) = self.relative {
            path.push(relative);
        }
        let roots = report
            .objects
            .iter()
            .map(|o| o.path.clone())
            .chain(shared.iter().cloned())
            .collect::<Vec<_>>();
        let target = paths::resolve(&path, &roots).map_err(|err| self.missing(&path, err))?;
        let meta = target.symlink_metadata()?;
        if !meta.is_file() || meta.permissions().mode() & 0o100 == 0 {
            return Err(Invalid("expected an executable app file".into()));
        }
        Ok(path)
    }

    /// Say that the package has no file at `path`, or only a broken link, and
    /// which one was expected. Any other error stays as it is.
    fn missing(&self, path: &Path, err: io::Error) -> BuildError {
        use io::ErrorKind::{NotADirectory, NotFound};
        if !matches!(err.kind(), NotFound | NotADirectory) {
            return err.into();
        }
        let expected = match self.relative {
            Some(relative) => format!("{}/{relative}", self.store_path),
            None => self.store_path.to_owned(),
        };
        Invalid(match path.is_symlink() {
            true => format!("the package's program is a link to a missing file: {expected}"),
            false => format!("the package has no program to run: {expected} does not exist"),
        })
    }
}
