use super::{Client, InstallError, LargeSource, Output, Record, Report, SelectError, evaluate};
use crate::nix::invalid;
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Portable tool lock. Authenticate the snapshot independently and replay
/// with [select_tool_locked] before substituting the selected output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRecord {
    pub selection: Record,
    /// One filename under the selected output's `bin` directory.
    pub main_program: String,
}

/// A tool selected by evaluation of a verified snapshot.
#[derive(Debug)]
pub struct Tool {
    output: Output,
    main_program: String,
}

/// Select a tool without consulting a catalog or running Nix. Prefer the
/// derivation's `bin` output, otherwise require `out`. The program name is
/// `meta.mainProgram`, then `pname`, then the unversioned derivation name.
/// The name is a prediction until [Tool::install] checks the actual file.
///
/// Only opt into this source on an explicit lookup miss. A failed signature,
/// network request or lock replay must not trigger a new selection.
pub fn select_tool(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
) -> Result<Tool, SelectError> {
    let (output, program) = evaluate(source, system, attr, None)?;
    let main_program = program.ok_or(SelectError::InvalidOutput)?;
    if matches!(main_program.as_str(), "" | "." | "..")
        || main_program.len() > 255
        || main_program.contains(['/', '\\'])
        || main_program.chars().any(char::is_control)
    {
        return Err(SelectError::InvalidOutput);
    }
    Ok(Tool {
        output,
        main_program,
    })
}

/// Re-evaluate the caller's independently requested tool and compare every
/// field, including the source hash, output choice and program name.
pub fn select_tool_locked(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    locked: &ToolRecord,
) -> Result<Tool, SelectError> {
    let tool = select_tool(source, system, attr)?;
    if tool.output.record() != &locked.selection || tool.main_program != locked.main_program {
        return Err(SelectError::LockMismatch);
    }
    Ok(tool)
}

impl Tool {
    pub fn record(&self) -> ToolRecord {
        ToolRecord {
            selection: self.output.record().clone(),
            main_program: self.main_program.clone(),
        }
    }

    /// Use [Output::resolve] to verify cache availability without downloading NARs.
    pub fn output(&self) -> &Output {
        &self.output
    }

    /// Substitute using [Output::install] and require an executable regular
    /// file at `bin/<main_program>` within the verified closure. Never execute it.
    /// Keep the prefix private until this succeeds. A failed executable check
    /// can leave a complete relocated closure, which the caller must discard.
    pub fn install<R: Read>(
        &self,
        client: &Client,
        store: &Path,
        prefix: &Path,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<Report, InstallError> {
        let report = self.output.install(client, store, prefix, fetch)?;
        let bin = report.objects[0].path.join("bin").join(&self.main_program);
        let program = bin.canonicalize().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("cannot resolve tool program {}: {err}", bin.display()),
            )
        })?;
        if !report.objects.iter().any(|o| program.starts_with(&o.path)) {
            return Err(invalid("tool program escapes the verified closure").into());
        }
        let metadata = program.metadata()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(invalid("expected an executable tool program").into());
        }
        Ok(report)
    }
}
