//! `jdix profile wipe-history`.
use super::args::WipeHistory;
use super::{Context, Error, Result};

pub fn wipe_history(_ctx: &Context, _cmd: WipeHistory) -> Result<()> {
    Err(Error::Unsupported("'profile wipe-history' yet".into()))
}
