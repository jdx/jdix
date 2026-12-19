//! `jdix flake ...`.
use super::args::{FlakeLock, FlakeMetadata, FlakePrefetch, FlakeShow, FlakeUpdate};
use super::{Context, Error, Result};

/// A flake asked for settings in `nixConfig`. jdix applies none of them yet.
pub fn warn_nix_config(ctx: &Context, names: &[&str]) -> Result<()> {
    for name in names {
        ctx.warn(&format!(
            "ignoring untrusted flake configuration setting '{name}'"
        ));
    }
    Ok(())
}

pub fn metadata(_ctx: &Context, _cmd: FlakeMetadata) -> Result<()> {
    Err(Error::Unsupported("'flake metadata' yet".into()))
}

pub fn show(_ctx: &Context, _cmd: FlakeShow) -> Result<()> {
    Err(Error::Unsupported("'flake show' yet".into()))
}

pub fn lock(_ctx: &Context, _cmd: FlakeLock) -> Result<()> {
    Err(Error::Unsupported("'flake lock' yet".into()))
}

pub fn update(_ctx: &Context, _cmd: FlakeUpdate) -> Result<()> {
    Err(Error::Unsupported("'flake update' yet".into()))
}

pub fn prefetch(_ctx: &Context, _cmd: FlakePrefetch) -> Result<()> {
    Err(Error::Unsupported("'flake prefetch' yet".into()))
}
