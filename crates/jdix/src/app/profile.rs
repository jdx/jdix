//! `jdix profile wipe-history`, which direnv runs after `print-dev-env --profile`.
use super::args::WipeHistory;
use super::devenv::{generations, lock_profile};
use super::{Context, Error, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub fn wipe_history(_ctx: &Context, cmd: WipeHistory) -> Result<()> {
    let Some(profile) = cmd.profile else {
        return Err(Error::Unsupported(
            "user profiles; pass '--profile <path>'".into(),
        ));
    };
    let profile = std::path::absolute(&profile)?;
    // Held until the old links are gone, so no writer switches generations
    // in between.
    let _lock = match lock_profile(&profile) {
        Ok(lock) => lock,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(Error::msg(format!(
                "opening lock file \"{}.lock\": No such file or directory",
                profile.display()
            )));
        }
        Err(err) => return Err(err.into()),
    };
    let (Some(parent), Some(name)) = (
        profile.parent(),
        profile.file_name().and_then(|n| n.to_str()),
    ) else {
        return Err(Error::msg("invalid profile path"));
    };
    let links = generations(parent, name)?;
    // Nothing to remove: upstream succeeds whatever the profile is, even
    // when it is missing.
    if links.is_empty() {
        return Ok(());
    }
    let current = fs::read_link(&profile).map_err(|err| {
        Error::msg(format!(
            "reading profile link \"{}\": {err}",
            profile.display()
        ))
    })?;
    // Without a current generation, every link could be the one in use.
    if !links.iter().any(|(_, link)| current == Path::new(link)) {
        return Err(Error::msg(format!(
            "profile \"{}\" does not point to one of its generations",
            profile.display()
        )));
    }
    for (_, link) in links {
        if current != Path::new(&link) {
            fs::remove_file(parent.join(&link))?;
        }
    }
    Ok(())
}
