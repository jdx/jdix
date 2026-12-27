//! The start script of nixpkgs' `buildFHSEnv`.
//!
//! It runs Bubblewrap with a new root directory, and two lines of it only work if the
//! store is in `/nix`: one binds `/nix`, which a host without Nix doesn't have, and a later
//! one binds the host's top directories over what was put into the C library of the store.
//! The store of jdix is below one of those directories. [adapt] binds them first and
//! makes `/nix` optional, in place and without a change of length.
//!
//! Only a script that is one of [SCRIPTS] from its first to its last byte is changed. A
//! line of it is a line of the template as it is, and nothing is cut, renamed or left out
//! to compare them. Shell code can change what is bound in too many ways to look for them.
//!
//! # Provenance and License
//!
//! The templates in `fhs/` are the text of `bwrapCmd` in
//! `pkgs/build-support/build-fhsenv-bubblewrap/default.nix` of nixpkgs
//! (<https://github.com/NixOS/nixpkgs>), as of these commits:
//!
//! - `22.11.sh`: `ea4c80b39be4c09702b0cb3b42eab59e2ba4f24b`, there in
//!   `pkgs/build-support/build-fhs-userenv-bubblewrap/default.nix`
//! - `23.05.sh`: `70bdadeb94ffc8806c0570eb5c2695ad29f0e421`
//! - `24.05.sh`: `b134951a4c9f3c995fd7be05f3243f8ecd65d798`
//! - `24.11.sh`: `50ab793786d9de88ee30ec4e4c24fb4236fc2674`
//! - `26.05.sh`: `16914089e6f00ca5242c1afa4af46c40a78fd547`
//!
//! Local changes: it is the text that Nix makes of it, without the indentation. What
//! depends on the package or its options was replaced by the marks that [Template]
//! describes, and the first and last line of the script file were added.
//!
//! SPDX-FileCopyrightText: 2003-2026 Eelco Dolstra and the Nixpkgs/NixOS contributors
//! SPDX-License-Identifier: MIT
//!
//! Permission is hereby granted, free of charge, to any person obtaining
//! a copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to
//! permit persons to whom the Software is furnished to do so, subject to
//! the following conditions:
//!
//! The above copyright notice and this permission notice shall be
//! included in all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
//! EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
//! MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
//! NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
//! LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
//! OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
//! WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use std::collections::BTreeMap;
use std::path::Path;

/// Much more than any of these scripts.
pub(crate) const MOST: u64 = 1 << 20;

/// Each text that nixpkgs had, by the first release with it.
pub(crate) const SCRIPTS: [&str; 5] = [
    include_str!("fhs/22.11.sh"),
    include_str!("fhs/23.05.sh"),
    include_str!("fhs/24.05.sh"),
    // Also 25.05 and 25.11.
    include_str!("fhs/24.11.sh"),
    include_str!("fhs/26.05.sh"),
];

/// All `extraPreBwrapCmds` that are known to change nothing here, each as a whole.
const EXTRA: [&str; 2] = [
    "",
    // Of zoom-us.
    "unset QT_PLUGIN_PATH",
];

/// How the script binds `/nix`. Up to nixpkgs 25.05, it is read-only.
const BINDS: [&str; 2] = ["--bind", "--ro-bind"];

/// Whether a path is the one of an object that jdix relocated, exactly as it is written
/// there.
pub type IsObject<'a> = &'a dyn Fn(&str) -> bool;

/// Change the two lines if `text` is exactly the known script, and return whether it is.
/// Anything else stays as it is.
pub(crate) fn adapt(text: &mut [u8], is_object: IsObject<'_>) -> bool {
    let new = std::str::from_utf8(text).ok();
    let Some(new) = new.and_then(|text| adapted(text, is_object)) else {
        return false;
    };
    text.copy_from_slice(new.as_bytes());
    true
}

/// Whether the file at `path` is a relocated start script that [adapt] would change, as
/// jdix 1.8.1 and earlier wrote them. This version writes other bytes for it with the same
/// [crate::TRANSFORM_VERSION], so whoever reuses files without comparing them has to ask.
pub fn is_old(path: &Path, is_object: IsObject<'_>) -> bool {
    read(path).is_some_and(|text| text.starts_with("#!") && adapted(&text, is_object).is_some())
}

/// The text of the file at `path`, if it can be such a script.
pub(crate) fn read(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    let read = meta.is_file() && meta.len() <= MOST;
    read.then(|| std::fs::read_to_string(path).ok()).flatten()
}

/// [adapt] of a text that is not in a file, such as the hook of a development shell. None
/// if there is nothing to change.
pub fn adapted(text: &str, is_object: IsObject<'_>) -> Option<String> {
    // Tests make what an earlier version leaves behind.
    #[cfg(debug_assertions)]
    if std::env::var_os("JDIX_TEST_OLD_FHS_START").is_some() {
        return None;
    }
    if text.len() as u64 > MOST {
        return None;
    }
    let host = "\n  \"${auto_mounts[@]}\"\n";
    let binds = BINDS.map(|bind| (bind, format!("\n  {bind} /nix /nix\n")));
    // Also no other one among the `extraBwrapArgs`.
    let mut binds = binds.iter().filter(|(_, line)| text.contains(line));
    let (Some((bind, nix)), None) = (binds.next(), binds.next()) else {
        return None;
    };
    if text.matches(nix).count() != 1 || text.matches(host).count() != 1 {
        return None;
    }
    let lines: Vec<_> = text.split('\n').collect();
    if !Template::all().any(|template| template.is(&lines, is_object)) {
        return None;
    }
    let first = format!("\n\"${{auto_mounts[@]}}\" {bind}-try /nix /nix\n");
    let new = text.replacen(nix, &first, 1).replacen(host, "\n", 1);
    (new.len() == text.len()).then_some(new)
}

/// One of [SCRIPTS] with some of the options of `buildFHSEnv`.
///
/// `[option]` at the start of a line says when it is there: in the file, in a hook, with or
/// without `privateTmp`, or with a second C library. A line of the form `  [--x]` has `--x` or
/// nothing after the indentation. The names in `<…>` are what [Self::is] takes there.
struct Template(Vec<&'static str>);

impl Template {
    fn all() -> impl Iterator<Item = Self> {
        let flags = [false, true];
        SCRIPTS.into_iter().flat_map(move |script| {
            flags.into_iter().flat_map(move |file| {
                flags.into_iter().flat_map(move |private| {
                    (flags.into_iter()).map(move |multi| Self::with(script, file, private, multi))
                })
            })
        })
    }

    fn with(script: &'static str, file: bool, private: bool, multi: bool) -> Self {
        let options = [
            ("[script]", file),
            ("[hook]", !file),
            ("[privateTmp]", private),
            ("[no privateTmp]", !private),
            ("[32-bit]", multi),
        ];
        // The last line has its end here, and an empty one behind it in the script.
        let lines = script.split('\n').filter_map(|line| {
            let option =
                (options.iter()).find_map(|(option, on)| Some((line.strip_prefix(option)?, *on)));
            let (line, on) = option.unwrap_or((line, true));
            on.then_some(line)
        });
        Self(lines.collect())
    }

    /// Whether `lines` are the script.
    fn is(&self, lines: &[&str], is_object: IsObject<'_>) -> bool {
        let Some(args) = self.0.iter().position(|line| *line == "  <args>") else {
            return false;
        };
        let (start, end) = (&self.0[..args], &self.0[args + 1..]);
        // `extraBwrapArgs` are one line or more, and an empty one if there are none.
        let Some(end_at) = (lines.len().checked_sub(end.len())).filter(|at| *at > args) else {
            return false;
        };
        let mut line = Line {
            objects: BTreeMap::new(),
            is_object,
        };
        let mut same = |forms: &[&'static str], lines: &[&str]| {
            (forms.iter().zip(lines)).all(|(form, text)| line.is(form, text))
        };
        same(start, &lines[..args])
            && lines[args].starts_with("  ")
            && lines[args..end_at].iter().all(|line| is_plain(line))
            && same(end, &lines[end_at..])
    }
}

/// Compares single lines of a script with those of a [Template].
struct Line<'a> {
    /// The object that each name in the template stands for.
    objects: BTreeMap<&'static str, String>,
    is_object: IsObject<'a>,
}

impl Line<'_> {
    fn is(&mut self, form: &'static str, line: &str) -> bool {
        if form == "<extra>" {
            return EXTRA.contains(&line);
        }
        if let Some(option) = form.strip_prefix("  [--") {
            let set = line.strip_prefix("  --");
            return line == "  " || set == option.strip_suffix(']');
        }
        let Some((before, name, after)) = hole(form) else {
            return line == form;
        };
        let Some(rest) = line.strip_prefix(before) else {
            return false;
        };
        let rest = match name {
            "bind" => (BINDS.into_iter())
                .find_map(|bind| rest.strip_prefix(bind).filter(|rest| rest.starts_with(' '))),
            "etc" => etc(rest),
            "program" => self.object(rest).map(|object| {
                let path = &rest[object.len()..];
                path.trim_start_matches(|c| is_name(c) || c == '/')
            }),
            _ => self.object(rest).and_then(|object| {
                let glibc = !name.starts_with("glibc") || is_glibc(object);
                let first = self.objects.entry(name).or_insert_with(|| object.into());
                (glibc && first == object).then(|| &rest[object.len()..])
            }),
        };
        rest.is_some_and(|rest| self.is(after, rest))
    }

    /// The path of an object that `text` starts with, and that ends there or goes on below it.
    /// Only one that the shell takes as it is, without a way up in the rest.
    fn object<'t>(&self, text: &'t str) -> Option<&'t str> {
        let end = text.find(|c: char| !(c.is_alphanumeric() || "/+-._".contains(c)));
        let path = &text[..end.unwrap_or(text.len())];
        if path.split('/').any(|name| name == "..") {
            return None;
        }
        let ends = path.match_indices('/').map(|(at, _)| at);
        let object = ends
            .chain([path.len()])
            .map(|at| &path[..at])
            .find(|path| (self.is_object)(path))?;
        let (_, name) = object.rsplit_once('/')?;
        name.chars().all(is_name).then_some(object)
    }
}

/// The first `<name>` in a line of a template, with what is before and after it.
fn hole(form: &'static str) -> Option<(&'static str, &'static str, &'static str)> {
    // `<<<"$x"` is no name.
    form.match_indices('<').find_map(|(at, _)| {
        let (name, after) = form[at + 1..].split_once('>')?;
        let named = !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric());
        named.then_some((&form[..at], name, after))
    })
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || "+-._".contains(c)
}

/// Whether the shell takes `line` as words that are just what is written there.
fn is_plain(line: &str) -> bool {
    line.chars().all(|c| is_name(c) || "/=:,@ ".contains(c))
}

/// Whether a relocated object, `<digits>-<name>`, is the C library.
fn is_glibc(object: &str) -> bool {
    let name = object.rsplit_once('/').map(|(_, name)| name);
    let name = name.and_then(|name| name.split_once('-'));
    name.is_some_and(|(_, name)| name.starts_with("glibc-"))
}

/// What follows the list of files in `/etc` that `text` starts with. All or none of them are
/// quoted.
fn etc(text: &str) -> Option<&str> {
    let end = text.find(';')?;
    let quote = if text.starts_with('\'') { "'" } else { "" };
    let known = text[..end].split(' ').all(|file| {
        let file = file.strip_prefix(quote);
        let file = file.and_then(|file| file.strip_suffix(quote));
        let name = file.and_then(|file| file.strip_prefix("/etc/"));
        name.is_some_and(|name| {
            (name.split('/'))
                .all(|part| !["", ".", ".."].contains(&part) && part.chars().all(is_name))
        })
    });
    known.then_some(&text[end..])
}
