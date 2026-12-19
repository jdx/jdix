//! `jdix profile wipe-history`, which direnv runs after `print-dev-env --profile`.
use super::args::WipeHistory;
use super::devenv::generations;
use super::{Context, Error, Result};
use std::fs;
use std::path::Path;

pub fn wipe_history(_ctx: &Context, cmd: WipeHistory) -> Result<()> {
    let Some(profile) = cmd.profile else {
        return Err(Error::Unsupported(
            "user profiles; pass '--profile <path>'".into(),
        ));
    };
    let profile = std::path::absolute(&profile)?;
    let lock = format!("{}.lock", profile.display());
    if !Path::new(&lock).exists() {
        return Err(Error::msg(format!(
            "opening lock file \"{lock}\": No such file or directory"
        )));
    }
    let (Some(parent), Some(name)) = (
        profile.parent(),
        profile.file_name().and_then(|n| n.to_str()),
    ) else {
        return Err(Error::msg("invalid profile path"));
    };
    let current = fs::read_link(&profile).ok();
    for (_, link) in generations(parent, name)? {
        if current.as_deref() != Some(Path::new(&link)) {
            fs::remove_file(parent.join(&link))?;
        }
    }
    Ok(())
}
