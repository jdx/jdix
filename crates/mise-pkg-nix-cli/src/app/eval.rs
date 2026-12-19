//! `jdix eval`.
use super::args::Eval;
use super::{Context, Error, Result};

pub fn eval(_ctx: &Context, _cmd: Eval) -> Result<()> {
    Err(Error::Unsupported("'eval' yet".into()))
}
