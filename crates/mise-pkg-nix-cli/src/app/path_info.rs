//! `jdix path-info`.
use super::args::PathInfo;
use super::{Context, Error, Result};

pub fn path_info(_ctx: &Context, _cmd: PathInfo) -> Result<()> {
    Err(Error::Unsupported("'path-info' yet".into()))
}
