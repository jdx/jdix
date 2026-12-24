//! Which Go modules a user's own Go settings keep from the public Go proxy:
//! `GOPRIVATE`, `GONOPROXY` and `GOPROXY`, see <https://go.dev/ref/mod#private-modules>.

use crate::BuildError;
use jdix_core::redact;
use std::ffi::OsString;
use std::fmt;
use std::io::{ErrorKind, Read};
use std::path::PathBuf;

const PUBLIC: &str = "proxy.golang.org";
const NAMES: [&str; 3] = ["GOPROXY", "GOPRIVATE", "GONOPROXY"];
/// The size of the file that `go env -w` writes.
const MAX_FILE: u64 = 1 << 20;

/// The Go settings of a user that decide which modules the public Go proxy
/// (`proxy.golang.org`) may be asked for.
///
/// [crate::PublicGoProxy] approves modules, and does not look at these. A host
/// that approves modules on its own calls [Self::check] for all of them before
/// the first request.
///
/// The default has nothing set, so it keeps no module from the public proxy.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct GoSettings {
    proxy: String,
    private: String,
    no_proxy: String,
}

impl GoSettings {
    /// The values as `go env` shows them. An empty one counts as unset.
    pub fn new(goproxy: &str, goprivate: &str, gonoproxy: &str) -> Self {
        Self {
            proxy: goproxy.into(),
            private: goprivate.into(),
            no_proxy: gonoproxy.into(),
        }
    }

    /// What this process and its user have set, in Go's order: first the
    /// environment, then the file that `go env -w` writes. That is `$GOENV`, or
    /// `go/env` in the user's configuration directory. `GOENV=off` reads none.
    ///
    /// It runs no Go, so it does not see the defaults in the `go.env` file of a
    /// Go installation. It reads nothing from a project. It fails if it cannot
    /// tell what is set: where the file is there but unreadable or no regular
    /// file, or has a relative path.
    pub fn from_env() -> Result<Self, BuildError> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// Like [Self::from_env], for the environment that `var` looks up.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, BuildError> {
        let [goproxy, goprivate, gonoproxy] = values(NAMES, var)?;
        Ok(Self::new(&goproxy, &goprivate, &gonoproxy))
    }

    /// Why these settings, read as in [Self::from_vars], keep a builder from
    /// starting that may ask for any Go module, each with the variable to set if
    /// the public servers may learn the names. Unlike jdix, such a builder also
    /// asks Go's checksum database, and it sees none of these settings. Only
    /// `GOPROXY` reaches it, from the environment and if `gets_proxy`.
    pub(crate) fn builder_refusals(
        var: impl Fn(&str) -> Option<OsString>,
        gets_proxy: bool,
    ) -> Result<Vec<(String, &'static str)>, BuildError> {
        let gets_proxy = gets_proxy && var("GOPROXY").is_some_and(|value| !value.is_empty());
        let names = ["GOPROXY", "GOPRIVATE", "GONOPROXY", "GONOSUMDB", "GOSUMDB"];
        let [goproxy, goprivate, gonoproxy, gonosumdb, gosumdb] = values(names, var)?;
        let settings = Self::new(&goproxy, &goprivate, &gonoproxy);
        // Go's word for an empty list, as an empty value counts as unset. A
        // pattern that Go can't read was meant to keep a name private too.
        let private = |list: &str| {
            list.split(',')
                .map(|text| text.trim().trim_end_matches('/'))
                .any(|text| !text.is_empty() && text != "none")
        };
        let mut refusals = Vec::new();
        if private(&goprivate) && (gonoproxy.is_empty() || gonosumdb.is_empty()) {
            let reason = "GOPRIVATE says that some modules are private";
            refusals.push((reason.to_owned(), "GOPRIVATE=none"));
        }
        if private(&gonoproxy) {
            let reason = "GONOPROXY keeps some modules from a proxy";
            refusals.push((reason.to_owned(), "GONOPROXY=none"));
        }
        if private(&gonosumdb) {
            let reason = "GONOSUMDB keeps some modules from the checksum database";
            refusals.push((reason.to_owned(), "GONOSUMDB=none"));
        }
        if let Some(proxy) = settings.other_proxy() {
            let public = "GOPROXY=https://proxy.golang.org";
            if !gets_proxy || ["'off'", "no proxy"].contains(&proxy.to_ascii_lowercase().as_str()) {
                let reason = match gets_proxy {
                    true => format!("GOPROXY names {proxy}"),
                    false => format!(
                        "GOPROXY names {proxy} first, and it is not sure that this builder uses that"
                    ),
                };
                refusals.push((reason, public));
            } else if !["", "sum.golang.org"].contains(&gosumdb.trim()) {
                let reason = "GOSUMDB is not sum.golang.org, which this builder would ask";
                refusals.push((reason.to_owned(), "GOSUMDB=sum.golang.org"));
            }
        }
        Ok(refusals)
    }

    /// Whether the public proxy may be asked for all of these modules, given as
    /// path and version. Nothing may be sent for any of them otherwise.
    ///
    /// A module is private if it matches `GONOPROXY`, or `GOPRIVATE` if that is
    /// not set. For all others, the first entry of `GOPROXY` has to be the
    /// public proxy. Go ignores a pattern that it cannot read, and takes a
    /// space before or after one as a part of it. Here the first is refused and
    /// the space is ignored, as either was meant to keep a name private.
    pub fn check<'a>(
        &self,
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<(), GoRefusal> {
        let modules: Vec<_> = modules.into_iter().collect();
        if modules.is_empty() {
            return Ok(());
        }
        let private = self.private_modules(modules.iter().copied())?;
        if let Some((path, version)) = private.first() {
            return Err(GoRefusal::Private {
                module: format!("{path}@{version}"),
                others: private.len() - 1,
                setting: self.private_setting(),
            });
        }
        self.check_proxy(modules.len())
    }

    /// What the public proxy may be asked for in a build that nobody is asked
    /// about: every module but the private ones that are only listed, which seem
    /// to be old lines of a `go.sum`. Return it from
    /// [crate::RecordedPlan::realize_trusted_choosing], which then never sends
    /// their names.
    ///
    /// It fails as [Self::check] does for the [crate::GoProxyRequest::required]
    /// modules, and with another proxy for all. `granted` has the modules, by path
    /// and version, that somebody allowed by name. These settings don't matter
    /// for them.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn approve(
        &self,
        requests: &[crate::GoProxyRequest],
        granted: impl Fn(&str, &str) -> bool,
    ) -> Result<crate::PublicGoProxy, GoRefusal> {
        let all = requests.iter().flat_map(crate::GoProxyRequest::modules);
        let mut open: std::collections::BTreeSet<_> = all.collect();
        open.retain(|(path, version)| !granted(path, version));
        if open.is_empty() {
            return Ok(crate::PublicGoProxy::for_requests(requests));
        }
        let mut private = self.private_modules(open.iter().copied())?;
        for module in &private {
            open.remove(module);
        }
        let kept: std::collections::BTreeSet<_> = private.iter().copied().collect();
        let required = requests.iter().flat_map(crate::GoProxyRequest::required);
        let required: std::collections::BTreeSet<_> = required.collect();
        private.retain(|module| required.contains(module));
        self.check(private)?;
        self.check_proxy(open.len())?;
        let all = requests.iter().flat_map(crate::GoProxyRequest::modules);
        crate::PublicGoProxy::new(all.filter(|module| !kept.contains(module)))
            .map_err(|_| unreachable!("requests have valid modules"))
    }

    /// The half of [Self::check] about `GOPROXY`, which is the same for every
    /// module. `modules` is how many there are, for the message.
    pub fn check_proxy(&self, modules: usize) -> Result<(), GoRefusal> {
        match self.other_proxy() {
            Some(proxy) if modules > 0 => Err(GoRefusal::Proxy { proxy, modules }),
            _ => Ok(()),
        }
    }

    /// Those of `modules` that the user calls private, as in [Self::check]. It
    /// fails for a malformed pattern, also if there are no modules.
    pub fn private_modules<'a>(
        &self,
        modules: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Vec<(&'a str, &'a str)>, GoRefusal> {
        let setting = self.private_setting();
        let list = match setting {
            "GONOPROXY" => &self.no_proxy,
            _ => &self.private,
        };
        let mut patterns = Vec::new();
        for text in list.split(',').map(str::trim) {
            let glob = text.strip_suffix('/').unwrap_or(text);
            if glob.is_empty() {
                continue;
            }
            patterns.push(Pattern::new(glob).ok_or_else(|| GoRefusal::Pattern {
                pattern: text.into(),
                setting,
            })?);
        }
        let mut modules: Vec<_> = modules.into_iter().collect();
        modules.retain(|(path, _)| patterns.iter().any(|pattern| pattern.matches(path)));
        Ok(modules)
    }

    /// The variable that says what is private: `GONOPROXY` if it is set, or
    /// else `GOPRIVATE`.
    pub fn private_setting(&self) -> &'static str {
        match self.no_proxy.is_empty() {
            true => "GOPRIVATE",
            false => "GONOPROXY",
        }
    }

    /// What Go would ask before the public proxy, for a message.
    fn other_proxy(&self) -> Option<String> {
        if self.proxy.is_empty() {
            return None;
        }
        let mut rest = self.proxy.as_str();
        let first = loop {
            let (entry, after) = rest.split_once([',', '|']).unwrap_or((rest, ""));
            rest = after;
            match entry.trim() {
                "" if rest.is_empty() => return Some("no proxy".into()),
                "" => {}
                entry => break entry,
            }
        };
        let (scheme, place) = first.split_once("://").unwrap_or(("https", first));
        if scheme.eq_ignore_ascii_case("https")
            && place.trim_end_matches('/').eq_ignore_ascii_case(PUBLIC)
        {
            return None;
        }
        if ["off", "direct"]
            .iter()
            .any(|word| first.eq_ignore_ascii_case(word))
        {
            return Some(format!("'{first}'"));
        }
        let kind = first.split_once(':').map_or("", |(kind, _)| kind);
        if kind.eq_ignore_ascii_case("file") || first.starts_with('/') {
            return Some("a local directory".into());
        }
        // A password with an unescaped comma ends only in a later entry.
        let may_be_cut = rest.contains('@');
        // Go takes no other word than those two.
        let is_address = first.contains(['.', ':', '/']);
        let shown = match may_be_cut || !is_address {
            true => None,
            false => shown_host(scheme, place),
        };
        Some(shown.unwrap_or_else(|| "another proxy".into()))
    }
}

/// The scheme, host and port of a proxy, for a message. Never a path, which can
/// have a token. None if it is unclear where the host is.
fn shown_host(scheme: &str, place: &str) -> Option<String> {
    let scheme = scheme.to_ascii_lowercase();
    if !["http", "https"].contains(&scheme.as_str()) {
        return None;
    }
    // This may be a password with an unescaped `/`.
    let tail = place.find(['/', '?', '#']).map_or("", |end| &place[end..]);
    if tail.contains('@') {
        return None;
    }
    let shown = redact::url(&format!("{scheme}://{place}"));
    let rest = shown.strip_prefix(&scheme)?.strip_prefix("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let address = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, Some(port)),
        _ => (address, None),
    };
    let name = match host.strip_prefix('[').and_then(|ip| ip.strip_suffix(']')) {
        Some(ip) => ip.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            !host.is_empty()
                && host
                    .chars()
                    .all(|char| char.is_ascii_alphanumeric() || "-._".contains(char))
        }
    };
    if !name || port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return None;
    }
    if address.eq_ignore_ascii_case(PUBLIC) && !path.trim_end_matches('/').is_empty() {
        return Some(format!("another path on {PUBLIC}"));
    }
    Some(format!("{scheme}://{authority}"))
}

/// A proxy can have a password.
impl fmt::Debug for GoSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoSettings")
            .field("other_proxy", &self.other_proxy())
            .field("private", &self.private)
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// Why [GoSettings::check] keeps modules from the public proxy.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum GoRefusal {
    /// Modules that the user called private.
    #[non_exhaustive]
    Private {
        /// The first of them, as `path@version`.
        module: String,
        /// How many more there are.
        others: usize,
        /// `GOPRIVATE` or `GONOPROXY`.
        setting: &'static str,
    },
    /// A pattern that Go cannot read, so that it is unknown what is private.
    #[non_exhaustive]
    Pattern {
        pattern: String,
        /// `GOPRIVATE` or `GONOPROXY`.
        setting: &'static str,
    },
    /// `GOPROXY` has something else first.
    #[non_exhaustive]
    Proxy {
        /// What that entry is, for a message: its host, or only its kind. It has
        /// no path, user name or password, which may be secrets.
        proxy: String,
        /// How many modules were to be asked for.
        modules: usize,
    },
}

impl GoRefusal {
    /// What is wrong, without a period.
    pub fn reason(&self) -> String {
        match self {
            Self::Private {
                module,
                others,
                setting,
            } => {
                let more = match others {
                    0 => " is".into(),
                    1 => " and 1 more module are".into(),
                    others => format!(" and {others} more modules are"),
                };
                format!(
                    "{module}{more} private ({setting}), and jdix gets Go modules only from {PUBLIC}"
                )
            }
            Self::Pattern { pattern, setting } => format!(
                "{setting} has the pattern '{pattern}', which Go cannot read, so it is unknown \
                 which Go modules are private"
            ),
            Self::Proxy { proxy, .. } => format!(
                "GOPROXY names {proxy} first, and jdix gets Go modules only from https://{PUBLIC}"
            ),
        }
    }

    /// What a user can do about it.
    pub fn advice(&self) -> String {
        match self {
            Self::Private { others, .. } => {
                let them = if *others == 0 { "it" } else { "them" };
                format!(
                    "Vendor {them}: run 'go mod vendor', add 'vendor' to Git, and set \
                     'vendorHash = null' in buildGoModule."
                )
            }
            Self::Pattern { setting, .. } => format!("Correct {setting} and try again."),
            Self::Proxy { modules, .. } => {
                let names = match modules {
                    1 => "the module name".into(),
                    modules => format!("the {modules} module names"),
                };
                format!(
                    "If the public proxy may learn {names}, run this again with \
                     GOPROXY=https://{PUBLIC}"
                )
            }
        }
    }
}

impl fmt::Display for GoRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. {}", self.reason(), self.advice())
    }
}

impl std::error::Error for GoRefusal {}

/// Where `go env -w` writes on `os`: see `go help env` and Go's
/// `os.UserConfigDir`.
fn values<const N: usize>(
    names: [&str; N],
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<[String; N], BuildError> {
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    let file = match env_file(std::env::consts::OS, &var) {
        Some(path) => read(path)?,
        None => Vec::new(),
    };
    let mut values = [const { String::new() }; N];
    for (name, value) in names.into_iter().zip(&mut values) {
        let set = match var(name) {
            Some(set) => set.into_string().ok(),
            None => String::from_utf8(in_file(&file, name).to_owned()).ok(),
        };
        *value = set.ok_or_else(|| BuildError::Invalid(format!("{name} is not valid UTF-8")))?;
    }
    Ok(values)
}

fn env_file(os: &str, var: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if let Some(file) = var("GOENV") {
        return (file != "off").then(|| file.into());
    }
    let dir = match os {
        "windows" => PathBuf::from(var("AppData")?),
        "macos" | "ios" => PathBuf::from(var("HOME")?).join("Library/Application Support"),
        _ => match var("XDG_CONFIG_HOME").map(PathBuf::from) {
            // Go uses no file then.
            Some(dir) if !dir.is_absolute() => return None,
            Some(dir) => dir,
            None => PathBuf::from(var("HOME")?).join(".config"),
        },
    };
    Some(dir.join("go").join("env"))
}

fn read(path: PathBuf) -> Result<Vec<u8>, BuildError> {
    let failed = |reason: &dyn fmt::Display| {
        BuildError::Invalid(format!("the Go settings in {}: {reason}", path.display()))
    };
    if !path.is_absolute() {
        // It could be a file of the project.
        return Err(failed(&"the path has to be absolute"));
    }
    if path.as_os_str() == "/dev/null" {
        // A usual way to say that there is no file, and empty for Go too.
        return Ok(Vec::new());
    }
    let regular = |metadata: std::fs::Metadata| match metadata.is_file() {
        true => Ok(()),
        false => Err(failed(&"not a regular file")),
    };
    // Links are followed. A pipe is not opened, and does not block if it takes
    // the place of the file.
    match std::fs::metadata(&path) {
        Ok(found) => regular(found)?,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(failed(&error)),
    }
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        rustix::fs::OFlags::NONBLOCK.bits() as i32,
    );
    let file = options.open(&path).map_err(|error| failed(&error))?;
    regular(file.metadata().map_err(|error| failed(&error))?)?;
    let mut text = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut text)
        .map_err(|error| failed(&error))?;
    if text.len() as u64 > MAX_FILE {
        return Err(failed(&"the file is too large"));
    }
    Ok(text)
}

/// The last `name=value` line, whose value has no quotes or escapes.
fn in_file<'a>(file: &'a [u8], name: &str) -> &'a [u8] {
    let lines = file.split(|byte| *byte == b'\n').rev();
    lines
        .filter_map(|line| line.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
        .next()
        .unwrap_or_default()
}

/// A pattern as in <https://pkg.go.dev/path#Match>, for the beginning of a
/// module path.
struct Pattern {
    terms: Vec<Term>,
    slashes: usize,
}

enum Term {
    /// Any characters but `/`.
    Star,
    /// One character but `/`.
    Any,
    One(char),
    /// `[a-z]`, or `[^a-z]` if negated.
    Class(bool, Vec<(char, char)>),
}

impl Pattern {
    /// None if it is malformed.
    fn new(text: &str) -> Option<Self> {
        let mut terms = Vec::new();
        let mut rest = text.chars().peekable();
        while let Some(char) = rest.next() {
            terms.push(match char {
                '*' => Term::Star,
                '?' => Term::Any,
                '\\' => Term::One(rest.next()?),
                '[' => {
                    let negated = rest.next_if_eq(&'^').is_some();
                    let mut ranges = Vec::new();
                    while ranges.is_empty() || rest.next_if_eq(&']').is_none() {
                        let low = bound(&mut rest)?;
                        let high = match rest.next_if_eq(&'-') {
                            Some(_) => bound(&mut rest)?,
                            None => low,
                        };
                        ranges.push((low, high));
                    }
                    Term::Class(negated, ranges)
                }
                char => Term::One(char),
            });
        }
        Some(Self {
            terms,
            slashes: text.matches('/').count(),
        })
    }

    /// Whether this matches as many leading elements of `path` as it has.
    fn matches(&self, path: &str) -> bool {
        let mut ends = path.match_indices('/').map(|(at, _)| at);
        let prefix = match ends.nth(self.slashes) {
            Some(end) => &path[..end],
            None if path.matches('/').count() == self.slashes => path,
            None => return false,
        };
        self.matches_all(&prefix.chars().collect::<Vec<_>>())
    }

    fn matches_all(&self, name: &[char]) -> bool {
        let (mut term, mut at) = (0, 0);
        // The term after the last star, and the end of what the star has.
        let mut star = None;
        loop {
            match (self.terms.get(term), name.get(at)) {
                (Some(Term::Star), _) => {
                    term += 1;
                    star = Some((term, at));
                    continue;
                }
                (Some(one), Some(char)) if one.accepts(*char) => {
                    term += 1;
                    at += 1;
                    continue;
                }
                (None, None) => return true,
                _ => {}
            }
            match &mut star {
                Some((next, end)) if name.get(*end).is_some_and(|char| *char != '/') => {
                    *end += 1;
                    (term, at) = (*next, *end);
                }
                _ => return false,
            }
        }
    }
}

/// An end of a range in a class.
fn bound(rest: &mut impl Iterator<Item = char>) -> Option<char> {
    match rest.next()? {
        '-' | ']' => None,
        '\\' => rest.next(),
        char => Some(char),
    }
}

impl Term {
    fn accepts(&self, char: char) -> bool {
        match self {
            Self::Star => false,
            Self::Any => char != '/',
            Self::One(own) => *own == char,
            Self::Class(negated, ranges) => {
                let within = |(low, high): &(char, char)| (*low..=*high).contains(&char);
                ranges.iter().any(within) != *negated
            }
        }
    }
}

#[cfg(test)]
mod tests;
