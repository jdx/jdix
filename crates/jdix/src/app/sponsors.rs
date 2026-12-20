//! `jdix sponsors`: print sponsors and funding information.
use super::Result;

pub const MESSAGE: &str = "\
jdix and the jdx.dev open source tools are sponsored by:

  entire.io - https://entire.io
  Omacom Foundation - https://omarchy.org/patrons/

View all sponsors: https://jdx.dev/sponsors.html";

pub fn run() -> Result<()> {
    println!("{MESSAGE}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_lists_sponsors_link() {
        assert!(MESSAGE.contains("https://jdx.dev/sponsors.html"));
        assert!(MESSAGE.contains("jdix"));
    }
}
