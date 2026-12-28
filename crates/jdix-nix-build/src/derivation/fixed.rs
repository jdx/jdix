//! Fixed-output derivations realized natively, without running a builder or
//! giving any sandbox network access. The output is pinned by its hash, so
//! any procedure that reproduces the pinned bytes is a valid realization.

use super::store::{LocalObject, Pool, StoreInputs, StoreOutput, nix32, remove_tree};
use super::{Inputs, STORE, check_name};
use crate::output::{DigestWriter, nar_digest};
use crate::{BuildError, Input};
use BuildError::{Invalid, Unsupported};
use base64::prelude::*;
use jdix_core::{checks, redact};
use jdix_store::Client;
use jdix_store::derivation::FixedHash;
use jdix_store::identity::FixedOutput;
use jdix_store::source::{Fetchzip, LargeSource, TarballLimits};
use md5::Md5;
use serde::Deserialize;
use serde_json::{Map, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

mod cargo_vendor;
mod deps;
mod earlier;
mod fetchpatch;
mod go_modules;
mod go_proxy;
mod mix_deps;
mod nupkg;
mod ordered_json;
mod pypi;
mod swiftpm_deps;
mod tar;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unzip;
mod yarn_classic;
use cargo_vendor::CargoVendorStaging;
use fetchpatch::{FetchPatch, MAX_PATCH};
use go_modules::GoModules;
use go_proxy::GoModule;
pub use go_proxy::PublicGoProxy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use go_proxy::{GoProxyInput, GoProxyLimits, GoProxyRequest};
use mix_deps::MixDeps;
use pypi::PypiFetch;
use swiftpm_deps::SwiftPmDeps;
use yarn_classic::YarnClassic;

const POLICY: &str = "mise-pkg-nix-build-fixed-v1";
/// Largest flat or single-file download.
const MAX_FILE: u64 = 1 << 30;
/// Largest NuGet package, which is rewritten in memory. nuget.org accepts
/// packages of up to 250 MB.
const MAX_NUPKG: u64 = 256 << 20;
/// Largest mirrors list read from a bound object.
pub(crate) const MAX_MIRRORS: u64 = 1 << 20;
/// Most bytes of the URLs that a recipe's `mirror://` URLs make with mirrors
/// that do not have a whole host. Such a URL has to be made before it is known
/// whether it can be downloaded. nixpkgs has no such mirror.
const MAX_OPEN_MIRRORS: usize = 16 << 20;

type Transport<'a> = Box<dyn FnMut(&str) -> io::Result<Box<dyn Read + 'a>> + 'a>;
type RequestTransport<'a> =
    Box<dyn FnMut(&crate::Request<'_>) -> io::Result<Box<dyn Read + 'a>> + 'a>;

fn boxed<'a, R: Read + 'a>(mut fetch: impl FnMut(&str) -> io::Result<R> + 'a) -> Transport<'a> {
    Box::new(move |key| fetch(key).map(|r| Box::new(r) as Box<dyn Read + 'a>))
}

/// Which modules of these requests the public Go proxy may learn. None for no.
#[cfg(any(target_os = "linux", target_os = "macos"))]
type AskGo<'a> =
    Box<dyn FnMut(&[GoProxyRequest]) -> Result<Option<PublicGoProxy>, BuildError> + 'a>;

enum Upstream<'a> {
    Get(Transport<'a>),
    Send(RequestTransport<'a>),
}

impl<'a> Upstream<'a> {
    fn get(&mut self, url: &str) -> io::Result<Box<dyn Read + 'a>> {
        self.get_from(url, None)
    }

    /// Like [Self::get], where only `hosts` may get the request.
    fn get_from(&mut self, url: &str, hosts: Option<&[&str]>) -> io::Result<Box<dyn Read + 'a>> {
        match self {
            Self::Get(fetch) => fetch(url),
            Self::Send(send) => send(&crate::Request {
                url,
                headers: &[],
                body: None,
                final_url: None,
                link: None,
                hosts,
            }),
        }
    }

    /// The same transport, which sets `requested` once it is used.
    fn watched<'b>(&'b mut self, requested: &'b Cell<bool>) -> Upstream<'b> {
        match self {
            Self::Get(fetch) => Upstream::Get(Box::new(move |url| {
                requested.set(true);
                fetch(url)
            })),
            Self::Send(send) => Upstream::Send(Box::new(move |request| {
                requested.set(true);
                send(request)
            })),
        }
    }
}

/// Network access for fixed-output derivations. The library never opens a
/// connection itself and never gives a builder network access.
///
/// Each fixed output is looked up in the binary cache first, if one is set.
/// On a miss, a supported fetcher is realized natively by downloading through
/// `upstream`, and the result is checked against the pinned hash before it
/// becomes a [LocalObject].
pub struct Fetcher<'a> {
    upstream: Upstream<'a>,
    cache: Option<(&'a Client, Transport<'a>)>,
    public_go_proxy: Option<&'a PublicGoProxy>,
    /// What [Self::ask_go] allowed, on top of [Self::public_go_proxy].
    allowed_go: Option<PublicGoProxy>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ask_go: Option<AskGo<'a>>,
}

impl<'a> Fetcher<'a> {
    /// `upstream` receives an HTTPS URL from the derivation and returns the
    /// response body. Return an error for any unsuccessful response. Set
    /// timeouts and restrict redirects. The URL can come from a lockfile in the
    /// source, so send a credential only to the exact host and port that it is
    /// configured for, and never on a redirect.
    pub fn new<R: Read + 'a>(upstream: impl FnMut(&str) -> io::Result<R> + 'a) -> Self {
        Self {
            upstream: Upstream::Get(boxed(upstream)),
            cache: None,
            public_go_proxy: None,
            allowed_go: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ask_go: None,
        }
    }

    /// Like [Self::new] with a transport that can also send the headers and
    /// POST bodies of [crate::Request], as [crate::FetchedSources::fetch_with]
    /// requires and `fetchgit` fixed-output derivations need.
    pub fn with_requests<R: Read + 'a>(
        mut send: impl FnMut(&crate::Request<'_>) -> io::Result<R> + 'a,
    ) -> Self {
        Self {
            upstream: Upstream::Send(Box::new(move |request| {
                send(request).map(|r| Box::new(r) as Box<dyn Read + 'a>)
            })),
            cache: None,
            public_go_proxy: None,
            allowed_go: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ask_go: None,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn with_public_go_proxy(mut self, policy: &'a PublicGoProxy) -> Self {
        self.public_go_proxy = Some(policy);
        self
    }

    /// Ask `ask` about the Go modules that nothing approves yet, before any is
    /// fetched. See [crate::RecordedPlan::realize_trusted_asking].
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn asking_for_go_modules(
        mut self,
        ask: impl FnMut(&[GoProxyRequest]) -> Result<Option<PublicGoProxy>, BuildError> + 'a,
    ) -> Self {
        self.ask_go = Some(Box::new(ask));
        self
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn asks_for_go_modules(&self) -> bool {
        self.ask_go.is_some()
    }

    /// Ask the host about `requests`, all in one question. Those that the
    /// caller's own list covers need none. Without a list that has every module
    /// that is required, this fails, and then nothing is approved.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn ask_for_go_modules(
        &mut self,
        mut requests: Vec<GoProxyRequest>,
    ) -> Result<(), BuildError> {
        requests.retain(|request| {
            let mut lists = self.public_go_proxy.into_iter().chain(&self.allowed_go);
            !lists.any(|list| list.covers(request))
        });
        let Some(first) = requests.first() else {
            return Ok(());
        };
        let allowed = match &mut self.ask_go {
            Some(ask) => ask(&requests)?,
            None => None,
        };
        let allowed = allowed.filter(|list| requests.iter().all(|r| list.has_required(r)));
        let Some(allowed) = allowed else {
            let drv = first.drv();
            return Err(unapproved(drv.strip_prefix(STORE).unwrap_or(drv)));
        };
        let policy = self
            .allowed_go
            .get_or_insert_with(|| self.public_go_proxy.cloned().unwrap_or_default());
        for request in &requests {
            policy.approve(request, &allowed);
        }
        Ok(())
    }

    /// Look up every fixed output in a binary cache before downloading it.
    /// `fetch` receives relative cache keys, as for [Client::install]. Return
    /// [io::ErrorKind::NotFound] for a missing `.narinfo`, which falls back
    /// to the upstream download. Any other failure stops the build.
    pub fn with_binary_cache<R: Read + 'a>(
        mut self,
        client: &'a Client,
        fetch: impl FnMut(&str) -> io::Result<R> + 'a,
    ) -> Self {
        self.cache = Some((client, boxed(fetch)));
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Json {
    version: u32,
    name: String,
    #[allow(dead_code)]
    system: String,
    builder: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    inputs: Inputs,
    outputs: BTreeMap<String, JsonOutput>,
    #[serde(default)]
    structured_attrs: Option<Attrs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonOutput {
    hash: String,
    method: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Method {
    Flat,
    Nar,
}

#[derive(Clone, Copy)]
enum Hash {
    Sha256([u8; 32]),
    Sha512([u8; 64]),
    /// Legacy hashes: accepted only via signed binary cache substitution
    /// (verified by signed SHA-256 narinfo), never for local downloads.
    Sha1([u8; 20]),
    Md5([u8; 16]),
}

impl Hash {
    fn sri(&self) -> String {
        match self {
            Hash::Sha256(h) => format!("sha256-{}", BASE64_STANDARD.encode(h)),
            Hash::Sha512(h) => format!("sha512-{}", BASE64_STANDARD.encode(h)),
            Hash::Sha1(h) => format!("sha1-{}", BASE64_STANDARD.encode(h)),
            Hash::Md5(h) => format!("md5-{}", BASE64_STANDARD.encode(h)),
        }
    }
}

struct GitCheckout {
    rev: String,
    checkout: crate::sources::Checkout,
}

/// What the fetcher's builder would do with the download.
enum Kind {
    /// The download is the output, a regular file.
    File { executable: bool },
    /// fetchzip: unpack a tarball, or a ZIP archive if its temporary name
    /// ends in `.zip`, and strip its lone top-level directory.
    Unpack(Fetchzip),
    /// `builtin:fetchurl` with `unpack`: the NAR of the output, compressed
    /// with xz if the URL ends in `.xz`.
    Nar { xz: bool },
    /// fetchNupkg: remove the signature from a NuGet package.
    Unsign,
    /// fetchpatch and fetchpatch2: normalize and filter a unified diff.
    Patch(FetchPatch),
    /// fetchgit: fetch one commit or tag over smart HTTP v2.
    Git(GitCheckout),
    /// Reconstruct a module's content-pinned NAR from its Go proxy ZIP.
    GoModule(GoModule),
    /// Pure inline file contents realized locally without a download or builder.
    Inline(Vec<u8>),
    /// nixpkgs `rustPlatform.fetchCargoVendor` staging directory.
    CargoVendorStaging(CargoVendorStaging),
    /// nixpkgs `fetchYarnDeps` offline cache of Yarn 1.
    YarnClassic(YarnClassic),
    /// The vendor directory of nixpkgs `buildGoModule`.
    GoModules(Box<GoModules>),
    /// The packages and repositories of nixpkgs' `fetchMixDeps`.
    MixDeps(MixDeps),
    /// The checkouts of nixpkgs' `fetchSwiftPMDeps`.
    SwiftPmDeps(SwiftPmDeps),
    /// `fetch-from-pypi.sh` download with optional PyPI JSON API fallback.
    Pypi(PypiFetch),
    /// An output that is here already, with the inputs that a plan has for it.
    /// Nothing fetches these: a replay reopens the output, and otherwise it is
    /// copied from an earlier build.
    Earlier(Vec<SourceInput>),
}

impl Kind {
    /// The inputs a dependency fetcher reads, such as the `src` with its
    /// lockfile. Other fetchers have none.
    fn sources(&self) -> Vec<&SourceInput> {
        match self {
            Kind::CargoVendorStaging(staging) => vec![&staging.src],
            Kind::YarnClassic(deps) => vec![&deps.src],
            Kind::GoModules(modules) => modules.sources(),
            Kind::MixDeps(deps) => deps.sources(),
            Kind::SwiftPmDeps(deps) => deps.sources(),
            Kind::Earlier(sources) => sources.iter().collect(),
            _ => Vec::new(),
        }
    }
}

/// A declared input (`Input::Source` or `Input::Output`) that a dependency
/// fetcher reads natively, with its store base name (`<hash>-<name>`).
#[derive(Clone, Debug)]
struct SourceInput {
    input: Input,
    name: String,
}

struct Recipe {
    urls: Vec<String>,
    /// The bound mirrors list, needed for `mirror://` URLs.
    mirrors: Option<MirrorList>,
    kind: Kind,
    /// Realize the output this way only when no sibling with the same
    /// output has another ready recipe, see [Fixed::rank].
    fallback: bool,
}

/// A bound source or input-derivation output that expands `mirror://` URLs.
#[derive(Clone)]
struct MirrorList {
    source: MirrorSource,
    /// Its store base name.
    name: String,
    format: ListFormat,
}

#[derive(Clone)]
enum MirrorSource {
    /// A declared input (`Input::Source` or `Input::Output`) bound in the pool.
    Input(Input),
    /// Static text extracted from a pure nixpkgs `writeText` input derivation.
    Inline(Vec<u8>),
}

/// Inline mirrors list contents keyed by the declared input, with its expected
/// store base name.
pub(crate) type InlineMirrors = BTreeMap<Input, (String, Vec<u8>)>;

#[derive(Clone, Copy)]
enum ListFormat {
    /// nixpkgs' `declare -a _mirror_<site>=(...)` lines (`mirrorsListFile`).
    Nixpkgs,
    /// Pre-0951abd8 nixpkgs' `write-mirror-list.sh` output (`mirrorsFile`):
    /// `<site>=<url>` or `<site>='<url1> <url2> ...'` lines from bash `set`.
    NixpkgsLegacy,
    /// One base URL per line, each joined to the file with `/`, as the
    /// reviewed zig-flake fetcher reads them. Its URLs use [LINES_SITE].
    Lines,
}

/// The `mirror://` site of a [ListFormat::Lines] list.
const LINES_SITE: &str = "list";

/// Where a fixed output's bytes came from. A receipt keeps the source of
/// its first realization, so reuse reports it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FixedSource {
    /// A signed binary cache.
    Cache,
    /// A native download through the upstream transport.
    Download,
}

/// The pinned hash of a fixed output that its own builder produces.
#[derive(Clone)]
pub(crate) struct Pin {
    drv: String,
    method: Method,
    hash: Hash,
}

impl Pin {
    /// The pin of the fixed-output derivation `drv` and its output's base
    /// name. MD5 and SHA-1 only identify an output that a signature vouches
    /// for, so no builder runs for them.
    pub(super) fn parse(drv: &str, json: &str) -> Result<(Self, String), BuildError> {
        let fixed = Fixed::parse(drv, json, &BTreeMap::new(), &InlineMirrors::new())?;
        if matches!(fixed.hash, Hash::Sha1(_) | Hash::Md5(_)) {
            return Err(Unsupported(format!(
                "fixed-output derivation {drv}: unsupported local build for legacy output hash"
            )));
        }
        let pin = Self {
            drv: fixed.drv,
            method: fixed.method,
            hash: fixed.hash,
        };
        Ok((pin, fixed.out))
    }

    fn failed(&self, reason: &str) -> BuildError {
        BuildError::Fixed {
            drv: self.drv.clone(),
            reason: reason.into(),
        }
    }

    /// Check a built output. As in Nix, it may not refer to any store path.
    pub(super) fn check(
        &self,
        path: &Path,
        references: &BTreeSet<String>,
    ) -> Result<(), BuildError> {
        if !self.matches(path)? {
            // What to write in the expression, as Nix reports it too.
            let actual = match self.hash {
                Hash::Sha512(_) => Hash::Sha512(match self.method {
                    Method::Nar => nar_digest::<Sha512>(path)?.into(),
                    Method::Flat => file_digest::<Sha512>(&mut fs::File::open(path)?)?.into(),
                }),
                _ => Hash::Sha256(match self.method {
                    Method::Nar => nar_digest::<Sha256>(path)?.into(),
                    Method::Flat => file_digest::<Sha256>(&mut fs::File::open(path)?)?.into(),
                }),
            };
            return Err(self.failed(&format!(
                "hash mismatch, expected {}, but the builder produced {}",
                self.hash.sri(),
                actual.sri()
            )));
        }
        match references.first() {
            Some(reference) => Err(self.failed(&format!(
                "a fixed output may not refer to a store path, but this one refers to {reference}"
            ))),
            None => Ok(()),
        }
    }

    /// Whether a local tree has the pinned output hash.
    fn matches(&self, path: &Path) -> Result<bool, BuildError> {
        if matches!(self.hash, Hash::Sha1(_) | Hash::Md5(_)) {
            return Err(Unsupported(format!(
                "fixed-output derivation {}: unsupported local verification for legacy output hash",
                self.drv
            )));
        }
        self.matches_any(path)
    }

    /// [Self::matches] for SHA-1 and MD5 too. They vouch for nothing alone.
    fn matches_any(&self, path: &Path) -> Result<bool, BuildError> {
        Ok(match (self.method, self.hash) {
            (Method::Nar, Hash::Sha256(h)) => nar_digest::<Sha256>(path)?[..] == h,
            (Method::Nar, Hash::Sha512(h)) => nar_digest::<Sha512>(path)?[..] == h,
            (Method::Nar, Hash::Sha1(h)) => nar_digest::<Sha1>(path)?[..] == h,
            (Method::Nar, Hash::Md5(h)) => nar_digest::<Md5>(path)?[..] == h,
            (Method::Flat, hash) => {
                let meta = path.symlink_metadata()?;
                if !meta.is_file() || executable(&meta) {
                    return Err(self.failed("expected a non-executable regular file"));
                }
                let mut file = fs::File::open(path)?;
                match hash {
                    Hash::Sha256(h) => file_digest::<Sha256>(&mut file)?[..] == h,
                    Hash::Sha512(h) => file_digest::<Sha512>(&mut file)?[..] == h,
                    Hash::Sha1(h) => file_digest::<Sha1>(&mut file)?[..] == h,
                    Hash::Md5(h) => file_digest::<Md5>(&mut file)?[..] == h,
                }
            }
        })
    }
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Pin").field(&self.hash.sri()).finish()
    }
}

/// Part of the recipe ID of a build.
impl serde::Serialize for Pin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let method = match self.method {
            Method::Flat => "flat",
            Method::Nar => "nar",
        };
        (method, self.hash.sri()).serialize(serializer)
    }
}

/// Why a fixed output has no native download.
#[derive(Debug, Clone)]
pub(crate) struct Refusal {
    pub(crate) reason: String,
    /// Whether its own builder may run instead. Not if the host has yet to
    /// allow the download: the builder would do the same without asking.
    pub(crate) runnable: bool,
}

/// A fixed-output derivation in a graph.
pub(super) struct Fixed {
    drv: String,
    /// Output base name, `<hash>-<name>`.
    pub(super) out: String,
    method: Method,
    hash: Hash,
    /// Direct inputs. Only a mirrors list is ever read.
    pub(super) inputs: BTreeSet<Input>,
    /// The reason it cannot be realized natively. A cache hit still works.
    recipe: Result<Recipe, String>,
    /// Its builder is part of Nix, so there is no program to run instead.
    builtin: bool,
}

/// Whether a derivation's outputs carry a hash. Anything that does not parse
/// here is left to the ordinary parser to reject.
pub(super) fn is_fixed(json: &str) -> bool {
    #[derive(Deserialize)]
    struct Probe {
        outputs: BTreeMap<String, ProbeOutput>,
    }
    #[derive(Deserialize)]
    struct ProbeOutput {
        #[serde(default)]
        hash: Option<serde::de::IgnoredAny>,
    }
    serde_json::from_str::<Probe>(json)
        .is_ok_and(|probe| probe.outputs.values().any(|o| o.hash.is_some()))
}

/// Extract the declared `out` store base name of a fixed-output derivation so
/// sibling fixed-output derivations (such as `fetchCargoVendor` staging reading
/// an uncached `fetchCrate` `src`) can resolve `Input::Output` edges.
pub(super) fn declared_out(json: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Probe {
        env: BTreeMap<String, String>,
    }
    let probe: Probe = serde_json::from_str(json).ok()?;
    let name = probe.env.get("out")?.strip_prefix(STORE)?;
    check_name(name).ok()?;
    Some(name.to_owned())
}

/// Check that the fixed-output derivation `drv` (a bare `.drv` name), whose
/// `out` was declared as `declared`, can be realized natively, before anything runs. A derivation [BuildGraph] cannot
/// parse fails here. Otherwise return its download, or why its fetcher is
/// unsupported, naming the derivation. A cache hit, or a sibling with the
/// same output path, can still realize that one. `recorded` says that the
/// output is here already, see [Fixed::recorded].
///
/// [BuildGraph]: super::BuildGraph
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn fetch_input(
    drv: &str,
    json: &str,
    declared: &str,
    input_outputs: &BTreeMap<Input, String>,
    public_go_proxy: Option<&PublicGoProxy>,
    recorded: Option<Present<'_>>,
) -> Result<Result<Download, Refusal>, BuildError> {
    let mut fixed = planned_fixed(drv, json, declared, input_outputs)?;
    if let Some(known) = recorded {
        fixed = fixed.recorded(json, input_outputs, known)?;
    }
    let undecided = public_go_proxy.is_some_and(PublicGoProxy::is_undecided);
    Ok(match fixed.recipe {
        Ok(recipe) if recipe.authorized(public_go_proxy) => Ok(Download {
            drv: drv.to_owned(),
            recipe,
        }),
        // Ask only if no sibling gets the same output without the proxy.
        Ok(recipe) if undecided => Ok(Download {
            drv: drv.to_owned(),
            recipe: Recipe {
                fallback: true,
                ..recipe
            },
        }),
        Ok(_) => Err(Refusal {
            reason: format!("{drv}: {UNAPPROVED}"),
            runnable: false,
        }),
        Err(reason) => Err(Refusal {
            reason: format!("fixed-output derivation {drv}: {reason}"),
            runnable: !fixed.builtin,
        }),
    })
}

/// Which fixed outputs are here already, by the base names of their
/// derivations: a receipt lists them as fetched, or an earlier build has them.
#[derive(Default)]
pub(crate) struct Recorded<'a> {
    pub(crate) drvs: BTreeSet<&'a str>,
    pub(crate) known: Known,
    /// The answers of the binary cache in the receipt to replay.
    pub(crate) narinfos: Option<&'a BTreeMap<String, Option<String>>>,
}

/// Which of the [Recorded] outputs without a native fetcher count.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Known {
    /// Those that an earlier release fetched itself.
    #[default]
    Earlier,
    /// All, where their own builders may run too.
    All,
}

impl<'a> Recorded<'a> {
    pub(crate) fn get(&self, drv: &str) -> Option<Present<'a>> {
        self.drvs.contains(drv).then_some(Present {
            known: self.known,
            narinfos: self.narinfos,
        })
    }
}

/// What is known about one of the [Recorded] outputs.
#[derive(Clone, Copy)]
pub(crate) struct Present<'a> {
    known: Known,
    narinfos: Option<&'a BTreeMap<String, Option<String>>>,
}

/// Why an output found in an earlier build can't be used.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) enum Unverified {
    /// The derivation has no pin that vouches for contents.
    Unsupported,
    /// It is not what the pin says, or can't be read.
    Damaged,
}

/// Check the tree at `path` against the pin of the fixed-output derivation
/// `drv` (a bare `.drv` name), whose `out` is `declared`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn matches_pin(
    drv: &str,
    json: &str,
    declared: &str,
    path: &Path,
) -> Result<(), Unverified> {
    let fixed = planned_fixed(drv, json, declared, &BTreeMap::new())
        .map_err(|_| Unverified::Unsupported)?;
    if matches!(fixed.hash, Hash::Sha1(_) | Hash::Md5(_)) {
        return Err(Unverified::Unsupported);
    }
    fixed.verify(path).map_err(|_| Unverified::Damaged)
}

/// Check a signed cache object at `path` against its pin. The signature makes up for a
/// weak SHA-1 or MD5, but the contents must match that too.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn check_signed(
    drv: &str,
    json: &str,
    declared: &str,
    path: &Path,
) -> Result<(), BuildError> {
    let fixed = planned_fixed(drv, json, declared, &BTreeMap::new())?;
    match fixed.pin().matches_any(path)? {
        true => Ok(()),
        false => Err(fixed.mismatch()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn supplied_nar_hash(
    drv: &str,
    json: &str,
    declared: &str,
) -> Result<FixedHash, BuildError> {
    planned_fixed(drv, json, declared, &BTreeMap::new())?.recursive_pin()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn planned_fixed(
    drv: &str,
    json: &str,
    declared: &str,
    input_outputs: &BTreeMap<Input, String>,
) -> Result<Fixed, BuildError> {
    let fixed =
        Fixed::parse(drv, json, input_outputs, &InlineMirrors::new()).map_err(|e| match e {
            BuildError::Json(source) => BuildError::DerivationJson {
                drv: drv.to_owned(),
                source,
            },
            e => e,
        })?;
    // The authenticated derivation's pin must produce the path the planner
    // requested from the cache and binds to dependent builds.
    let pinned = fixed.store_path();
    if pinned != declared {
        return Err(Invalid(format!(
            "{drv}: declared output {declared} is not the pinned {pinned}"
        )));
    }
    Ok(fixed)
}

const UNAPPROVED: &str = "public Go proxy fetch requires host approval";

fn unapproved(drv: &str) -> BuildError {
    Unsupported(format!("{drv}: {UNAPPROVED}"))
}

/// A supported fetcher's download, before its mirrors list is known.
pub(crate) struct Download {
    drv: String,
    recipe: Recipe,
}

impl Download {
    /// Declared input and base name of the mirrors list its `mirror://` URLs
    /// need, if any.
    pub(crate) fn mirrors(&self) -> Option<(&Input, &str)> {
        let list = self.recipe.mirrors.as_ref()?;
        match &list.source {
            MirrorSource::Input(input) => Some((input, list.name.as_str())),
            MirrorSource::Inline(_) => None,
        }
    }

    /// The declared inputs a dependency fetcher (such as `fetchCargoVendor`) reads,
    /// such as the `src` with its lockfile.
    pub(crate) fn sources(&self) -> impl Iterator<Item = &Input> {
        self.recipe.kind.sources().into_iter().map(|src| &src.input)
    }

    /// Whether it has a URL the transport may be asked for, once `mirror://`
    /// URLs are expanded with the mirrors list's contents `list`.
    pub(crate) fn has_url(&self, list: Option<&[u8]>) -> Result<bool, BuildError> {
        self.recipe.has_url(&self.drv, list)
    }

    /// See [Fixed::rank].
    pub(crate) fn fallback(&self) -> bool {
        self.recipe.fallback
    }
}

impl Recipe {
    fn authorized(&self, public_go_proxy: Option<&PublicGoProxy>) -> bool {
        match &self.kind {
            Kind::GoModule(module) => public_go_proxy.is_some_and(|policy| policy.allows(module)),
            // Which modules it needs is only known from the source, so each is
            // checked before its download.
            Kind::GoModules(_) => public_go_proxy.is_some(),
            _ => true,
        }
    }

    /// The URLs the transport may be asked for, in order, with `mirror://`
    /// URLs expanded from `mirrors`. Fetching, planning and BuildGraph's
    /// choice among siblings all use this.
    fn urls<'a>(
        &'a self,
        drv: &str,
        mirrors: &'a BTreeMap<String, Vec<String>>,
    ) -> Result<impl Iterator<Item = String> + 'a, BuildError> {
        // Check every URL up front, then expand mirrors lazily: the first
        // usable URL never needs the whole product of URLs and mirror bases.
        let mut sources = Vec::with_capacity(self.urls.len());
        let mut open_mirrors: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        let mut left = MAX_OPEN_MIRRORS;
        for url in &self.urls {
            sources.push(match url.strip_prefix("mirror://") {
                Some(rest) => {
                    let (site, file) = rest
                        .split_once('/')
                        .filter(|(site, file)| !site.is_empty() && !file.is_empty())
                        .ok_or_else(|| Invalid(format!("{drv}: bad URL {}", redact::url(url))))?;
                    // Like fetchurl, skip an unknown site. No mirror helps if
                    // the file is not fit for a URL.
                    let bases = mirrors
                        .get(site)
                        .filter(|_| !has_blank(file))
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    if !bases.is_empty() {
                        let (count, bytes) = *open_mirrors.entry(site).or_insert_with(|| {
                            let open = bases.iter().filter(|base| mirror_host(base) == Host::Open);
                            open.fold((0, 0), |(n, bytes), base| (n + 1, bytes + base.len()))
                        });
                        // A few bytes more for each, so that none is free.
                        left = count
                            .checked_mul(file.len() + 32)
                            .and_then(|files| left.checked_sub(files)?.checked_sub(bytes))
                            .ok_or_else(|| {
                                Unsupported(format!(
                                    "{drv}: too many mirror:// URLs for mirrors without a host"
                                ))
                            })?;
                    }
                    (bases, file)
                }
                None => (std::slice::from_ref(url), ""),
            });
        }
        // Only HTTPS without credentials goes to the transport, never plain
        // HTTP, FTP or a file. Like an unreachable mirror, skip the rest.
        Ok(sources
            .into_iter()
            .flat_map(|(bases, file)| bases.iter().map(move |base| format!("{base}{file}")))
            .filter(|url| downloadable(url)))
    }

    /// Whether [Self::urls] is nonempty with the mirrors list's contents `list`,
    /// or the recipe produces its output locally without downloading.
    fn has_url(&self, drv: &str, list: Option<&[u8]>) -> Result<bool, BuildError> {
        if !self.kind.sources().is_empty()
            || matches!(
                self.kind,
                Kind::Inline(_) | Kind::Pypi(_) | Kind::Earlier(_)
            )
        {
            return Ok(true);
        }
        let mirrors = match (&self.mirrors, list) {
            (Some(mirrors), Some(text)) => parse_mirrors(text, mirrors)?,
            _ => BTreeMap::new(),
        };
        Ok(self.urls(drv, &mirrors)?.next().is_some())
    }
}

/// Structured attributes with each key at most once. A JSON object with a
/// repeated key would otherwise keep only its last value.
struct Attrs(Map<String, Value>);

impl<'de> Deserialize<'de> for Attrs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Attrs;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of structured attributes")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Attrs, A::Error> {
                let mut attrs = Map::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if attrs.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate attribute {key}"
                        )));
                    }
                    attrs.insert(key, value);
                }
                Ok(Attrs(attrs))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

fn decode<const N: usize>(text: &str) -> Option<[u8; N]> {
    BASE64_STANDARD.decode(text).ok()?.try_into().ok()
}

impl Fixed {
    pub(super) fn parse(
        drv: &str,
        text: &str,
        input_outputs: &BTreeMap<Input, String>,
        inline_mirrors: &InlineMirrors,
    ) -> Result<Self, BuildError> {
        check_name(drv)?;
        let json: Json = serde_json::from_str(text)?;
        if !drv.ends_with(".drv") || json.version != 4 {
            return Err(Unsupported("expected v4 .drv".into()));
        }
        let unsupported =
            |reason: &str| Unsupported(format!("fixed-output derivation {drv}: {reason}"));
        let output = json
            .outputs
            .get("out")
            .filter(|_| json.outputs.len() == 1)
            .ok_or_else(|| unsupported("expected one output named out"))?;
        let method = match output.method.as_str() {
            "flat" => Method::Flat,
            "nar" => Method::Nar,
            other => return Err(unsupported(&format!("output method {other}"))),
        };
        let (algo, digest) = output
            .hash
            .split_once('-')
            .ok_or_else(|| Invalid(format!("{drv}: expected an SRI output hash")))?;
        let bad = || Invalid(format!("{drv}: bad output hash {}", output.hash));
        let (hash, fixed) = match algo {
            "sha256" => {
                let h = decode(digest).ok_or_else(bad)?;
                let fixed = match method {
                    Method::Flat => FixedHash::Flat(h),
                    Method::Nar => FixedHash::Nar(h),
                };
                (Hash::Sha256(h), fixed)
            }
            "sha512" => {
                let h = decode(digest).ok_or_else(bad)?;
                let fixed = match method {
                    Method::Flat => FixedHash::FlatSha512(h),
                    Method::Nar => FixedHash::NarSha512(h),
                };
                (Hash::Sha512(h), fixed)
            }
            "sha1" => {
                let h = decode(digest).ok_or_else(bad)?;
                let fixed = match method {
                    Method::Flat => FixedHash::FlatSha1(h),
                    Method::Nar => FixedHash::NarSha1(h),
                };
                (Hash::Sha1(h), fixed)
            }
            "md5" => {
                let h = decode(digest).ok_or_else(bad)?;
                let fixed = match method {
                    Method::Flat => FixedHash::FlatMd5(h),
                    Method::Nar => FixedHash::NarMd5(h),
                };
                (Hash::Md5(h), fixed)
            }
            other => return Err(unsupported(&format!("{other} output hash"))),
        };
        let path = FixedOutput::from_hash(&json.name, fixed)
            .map_err(|_| Invalid(format!("{drv}: invalid output name {}", json.name)))?
            .path;
        if json.env.get("out") != Some(&path) {
            return Err(Invalid(format!("{drv}: out does not match {path}")));
        }
        let out = path[STORE.len()..].to_owned();
        let inputs = json.inputs.required().map_err(|e| match e {
            Invalid(reason) => Invalid(format!("{drv}: {reason}")),
            e => e,
        })?;
        let recipe = if matches!(hash, Hash::Sha1(_) | Hash::Md5(_)) {
            Err(format!("unsupported local download for {algo} output hash"))
        } else if let Some(recipe) = builtin_fetchurl(&json, method, &inputs) {
            recipe
        } else if json.builder.starts_with("builtin:") {
            Err(format!(
                "{} for a fixed output is unsupported",
                json.builder
            ))
        } else {
            match &json.structured_attrs {
                Some(Attrs(attrs)) => {
                    if attrs.contains_key("urls") {
                        recipe(attrs, method, hash, &inputs, input_outputs, inline_mirrors)
                    } else if is_fetchgit_builder(
                        &json,
                        attrs.get("fetcher").and_then(Value::as_str),
                        &inputs,
                    ) {
                        if json.env.len() == 1 {
                            fetchgit_recipe(attrs, method, hash)
                        } else {
                            Err("custom fetchgit env is unsupported".into())
                        }
                    } else {
                        dependencies(&json, Some(attrs), method, &inputs, input_outputs)
                            .unwrap_or_else(|| {
                                Err("unsupported fetcher without fetchurl's urls".into())
                            })
                    }
                }
                None => {
                    let module = (method == Method::Nar)
                        .then(|| go_proxy::recipe(&json, &inputs))
                        .flatten()
                        .map(Ok);
                    module
                        .or_else(|| {
                            zig_mirrors(&json, method, hash, &inputs, input_outputs, inline_mirrors)
                        })
                        .or_else(|| pypi::recipe(&json, method, &inputs))
                        // Before `fetchurl`, which takes any builder with `urls`.
                        .or_else(|| unstructured_fetchgit(&json, method, hash, &inputs))
                        .or_else(|| {
                            unstructured_fetchurl(
                                &json,
                                method,
                                hash,
                                &inputs,
                                input_outputs,
                                inline_mirrors,
                            )
                        })
                        .or_else(|| inline_shell_file(&json, method, &inputs))
                        .or_else(|| dependencies(&json, None, method, &inputs, input_outputs))
                        .unwrap_or_else(|| {
                            Err("unsupported fetcher without structured fetchurl attributes".into())
                        })
                }
            }
        };
        Ok(Self {
            drv: drv.into(),
            out,
            method,
            hash,
            inputs,
            recipe,
            builtin: json.builder.starts_with("builtin:"),
        })
    }

    /// For an output that is here already, see [Recorded]: also accept what only
    /// an earlier release fetched itself, and [Known::All] others. This plans the
    /// output, the former as that release did, so that it also reads the receipt.
    /// It says nothing about the contents. [Self::reopen_download] and
    /// [Self::copy_earlier] still hold them to the pinned hash, and a replay to
    /// the receipt's.
    pub(super) fn recorded(
        mut self,
        text: &str,
        input_outputs: &BTreeMap<Input, String>,
        Present { known, narinfos }: Present<'_>,
    ) -> Result<Self, BuildError> {
        if let (Ok(recipe), Some(narinfos)) = (&mut self.recipe, narinfos)
            && let Kind::GoModules(modules) = &mut recipe.kind
        {
            modules.keep_recorded_patches(narinfos);
        }
        // No release fetched an output with a legacy hash.
        if self.recipe.is_ok() || matches!(self.hash, Hash::Sha1(_) | Hash::Md5(_)) {
            return Ok(self);
        }
        let json: Json = serde_json::from_str(text)?;
        let structured = json.structured_attrs.as_ref().map(|Attrs(attrs)| attrs);
        let sources = earlier::sources(&json, structured, self.method, &self.inputs, input_outputs)
            // No builder runs, so it needs nothing.
            .or_else(|| (known == Known::All).then(Vec::new));
        if let Some(sources) = sources {
            self.recipe = Ok(Recipe {
                urls: Vec::new(),
                mirrors: None,
                kind: Kind::Earlier(sources),
                fallback: false,
            });
        }
        Ok(self)
    }

    /// The inputs and expected store base names this realization reads (either
    /// a mirrors list or the sources of a dependency fetcher).
    pub(super) fn required_inputs(&self) -> Vec<(&Input, &str)> {
        let Ok(recipe) = &self.recipe else {
            return Vec::new();
        };
        match &recipe.mirrors {
            Some(list) => match &list.source {
                MirrorSource::Input(input) => vec![(input, list.name.as_str())],
                MirrorSource::Inline(_) => Vec::new(),
            },
            None => recipe
                .kind
                .sources()
                .into_iter()
                .map(|src| (&src.input, src.name.as_str()))
                .collect(),
        }
    }

    /// The order among recipes for the same output, lowest first: one that
    /// needs no input before one that reads a lockfile from a `src`, and a
    /// fallback, which tries a single URL that a script only predicts or can
    /// refuse its source after its first download, last.
    pub(super) fn rank(&self) -> (bool, bool) {
        let fallback = self.recipe.as_ref().is_ok_and(|recipe| recipe.fallback);
        (fallback, self.reads_src())
    }

    /// Whether it reads a lockfile from a `src` before it can download.
    pub(super) fn reads_src(&self) -> bool {
        self.recipe
            .as_ref()
            .is_ok_and(|recipe| !recipe.kind.sources().is_empty())
    }

    /// Whether it can be fetched with `inputs`: its fetcher is supported and
    /// it has a URL to download once its bound mirrors list is expanded.
    /// `has_local_output` reports whether an `Input::Output` producer exists in
    /// the graph with the expected output base name.
    pub(super) fn ready(
        &self,
        inputs: &StoreInputs,
        has_local_output: impl Fn(&str, &str, &str) -> bool,
    ) -> bool {
        let Ok(recipe) = &self.recipe else {
            return false;
        };
        if !recipe.authorized(None) {
            // The closure planner can explicitly prefer an authorized recipe.
            return false;
        }
        let sources = recipe.kind.sources();
        if !sources.is_empty() {
            return sources.into_iter().all(|src| {
                let expected = format!("{STORE}{}", src.name);
                inputs.bindings.get(&src.input) == Some(&expected)
                    || matches!(
                        &src.input,
                        Input::Output { drv, output } if has_local_output(drv, output, &src.name)
                    )
            });
        }
        let list = match &recipe.mirrors {
            None => None,
            Some(list) => match &list.source {
                MirrorSource::Inline(text) => Some(text.clone()),
                MirrorSource::Input(input) => {
                    let expected = format!("{STORE}{}", list.name);
                    let object = inputs
                        .bindings
                        .get(input)
                        .filter(|path| path.as_str() == expected)
                        .and_then(|path| inputs.objects.iter().find(|o| &o.store_path == path));
                    match object.map(|object| read_list(&object.path)) {
                        Some(Ok(text)) => Some(text),
                        _ => return false,
                    }
                }
            },
        };
        recipe.has_url(&self.drv, list.as_deref()).unwrap_or(false)
    }

    fn store_path(&self) -> String {
        format!("{STORE}{}", self.out)
    }

    /// Whether this may ask the public Go proxy for modules.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn is_go(&self) -> bool {
        self.recipe
            .as_ref()
            .is_ok_and(|recipe| matches!(recipe.kind, Kind::GoModule(_) | Kind::GoModules(_)))
    }

    /// What this may ask the public Go proxy for, from its source in `pool`.
    /// `None` if that is nothing, also when the source cannot be used: then the
    /// fetch says why, and it has no approval.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn go_request(&self, pool: &Pool) -> Option<GoProxyRequest> {
        let (go_sum, modules, required) = match &self.recipe.as_ref().ok()?.kind {
            Kind::GoModule(module) => (None, BTreeSet::from([module.clone()]), None),
            Kind::GoModules(modules) => {
                let go_sum = go_modules::go_sum(modules, pool)?;
                let listed = go_proxy::listed(&go_sum).ok()?;
                (Some(go_sum), listed, go_modules::required(modules, pool))
            }
            _ => return None,
        };
        let drv = format!("{STORE}{}", self.drv);
        (!modules.is_empty()).then(|| GoProxyRequest::new(drv, go_sum, modules, required))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn recursive_pin(&self) -> Result<FixedHash, BuildError> {
        match (self.method, self.hash) {
            (Method::Nar, Hash::Sha256(digest)) => Ok(FixedHash::Nar(digest)),
            (Method::Nar, Hash::Sha512(digest)) => Ok(FixedHash::NarSha512(digest)),
            (Method::Nar, Hash::Sha1(_) | Hash::Md5(_)) => Err(Unsupported(format!(
                "{}: unsupported hash algorithm for supplied NAR",
                self.drv
            ))),
            (Method::Flat, _) => Err(Invalid(format!(
                "{}: a supplied NAR requires a recursive output",
                self.drv
            ))),
        }
    }

    fn recipe_id(&self) -> Result<String, BuildError> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            POLICY,
            self.store_path(),
        ))?)))
    }

    // Locate only the path derived from this recipe. Check the original
    // fixed-output hash here. realize also checks the recorded NAR hash.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn reopen_download(
        &self,
        builds: &Path,
        receipt: &crate::FetchedOutput,
    ) -> Result<(PathBuf, LocalObject), BuildError> {
        if receipt.drv.strip_prefix(STORE) != Some(self.drv.as_str())
            || receipt.store_path != self.store_path()
        {
            return Err(Invalid("unexpected fixed-output receipt".into()));
        }
        let directory = builds.join(self.recipe_id()?);
        super::store::private_dir(&directory)?;
        let path = directory.join(&self.out);
        self.verify(&path)?;
        Ok((
            directory,
            LocalObject {
                store_path: self.store_path(),
                nar_hash: receipt.nar_hash.clone(),
                path,
                references: BTreeSet::new(),
            },
        ))
    }

    /// Whether it can take the place of a recipe with the same output that
    /// refuses its input. Only one that reads nothing except `inputs`, the
    /// store base names of what the refusing one has, as nothing else was
    /// planned for. One whose mirrors list is an input is left out: recipes
    /// that refuse a lockfile have no such list.
    pub(super) fn can_replace(&self, inputs: &BTreeSet<&str>) -> bool {
        let Ok(recipe) = &self.recipe else {
            return false;
        };
        let list = match recipe.mirrors.as_ref().map(|list| &list.source) {
            None => None,
            Some(MirrorSource::Inline(text)) => Some(text.as_slice()),
            Some(MirrorSource::Input(_)) => return false,
        };
        self.required_inputs()
            .iter()
            .all(|(_, name)| inputs.contains(name))
            && recipe.has_url(&self.drv, list).unwrap_or(false)
    }

    /// Reuse a receipt, or reserve a directory under `builds` and fill it
    /// from `earlier`, which an earlier build left, from the binary cache or by
    /// a native download, with the first of this recipe and `alternatives` that
    /// supports its input.
    pub(super) fn realize(
        &self,
        (alternatives, earlier): (&[Fixed], Option<&Path>),
        builds: &Path,
        pool: &Pool,
        fetcher: Option<&mut Fetcher<'_>>,
        receipts: &mut BTreeMap<PathBuf, (LocalObject, FixedSource)>,
    ) -> Result<(StoreOutput, FixedSource), BuildError> {
        let id = self.recipe_id()?;
        let directory = builds.join(&id);
        let (object, source) = if let Some((object, source)) = receipts.get(&directory) {
            if nix32(&nar_digest::<Sha256>(&object.path)?.into()) != object.nar_hash {
                return Err(BuildError::Output(object.path.clone()));
            }
            (object.clone(), *source)
        } else {
            if earlier.is_none() && fetcher.is_none() {
                return Err(Unsupported(format!(
                    "fixed-output derivation {} needs a Fetcher",
                    self.drv
                )));
            }
            reserve(&directory)?;
            let filled = match (earlier, fetcher) {
                (Some(earlier), _) => self.copy_earlier(earlier, &directory),
                (None, Some(fetcher)) => self.fill(alternatives, &directory, pool, fetcher),
                (None, None) => unreachable!("checked above"),
            }
            .inspect_err(|_| {
                // Only clean a reservation this invocation created, with the
                // private state a substitution into it records beside it.
                let _ = remove_tree(&directory);
                let _ = remove_state(&directory);
            })?;
            receipts.insert(directory, filled.clone());
            filled
        };
        let output = StoreOutput {
            runtime_closure: vec![object.clone()],
            object,
            recipe_id: id,
            // A fixed output is pinned by its hash, not scanned.
            dangling: Default::default(),
        };
        Ok((output, source))
    }

    /// Copy the output from an earlier build and hold the copy, which nothing
    /// else can change, to the pinned hash. What the earlier build does with its
    /// own from then on doesn't matter.
    fn copy_earlier(
        &self,
        earlier: &Path,
        directory: &Path,
    ) -> Result<(LocalObject, FixedSource), BuildError> {
        let path = directory.join(&self.out);
        crate::output::copy_tree(earlier, &path)?;
        crate::output::canonicalize(&path)?;
        self.verify(&path).map_err(|error| match error {
            BuildError::Fixed { drv, reason } => BuildError::Fixed {
                drv,
                reason: format!("{reason}: {} changed", earlier.display()),
            },
            error => error,
        })?;
        let nar_hash = match (self.method, self.hash) {
            (Method::Nar, Hash::Sha256(hash)) => nix32(&hash),
            _ => nix32(&nar_digest::<Sha256>(&path)?.into()),
        };
        let object = LocalObject {
            store_path: self.store_path(),
            nar_hash,
            path,
            references: BTreeSet::new(),
        };
        Ok((object, FixedSource::Download))
    }

    fn fill(
        &self,
        alternatives: &[Fixed],
        directory: &Path,
        pool: &Pool,
        fetcher: &mut Fetcher<'_>,
    ) -> Result<(LocalObject, FixedSource), BuildError> {
        if let Some((client, fetch)) = &mut fetcher.cache
            && let Some(object) = self.substitute(client, fetch, directory)?
        {
            return Ok((object, FixedSource::Cache));
        }
        let mut refusal = None;
        for fixed in std::iter::once(self).chain(alternatives) {
            // Nobody was asked about one that only now has to take over.
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if refusal.is_some()
                && fetcher.asks_for_go_modules()
                && let Some(request) = fixed.go_request(pool)
            {
                fetcher.ask_for_go_modules(vec![request])?;
            }
            // A recipe can refuse an input that it has only now read. That is
            // the one failure that leaves the output to another recipe, and
            // only before the first request: a failed download, a mismatch or
            // anything else about received data is final.
            let requested = Cell::new(false);
            let mut watched = Fetcher {
                upstream: fetcher.upstream.watched(&requested),
                cache: None,
                public_go_proxy: fetcher.allowed_go.as_ref().or(fetcher.public_go_proxy),
                allowed_go: None,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                ask_go: None,
            };
            match fixed.fetch(directory, pool, &mut watched) {
                Err(error @ Unsupported(_)) if !requested.get() => {
                    refusal.get_or_insert(error);
                    clear(directory)?;
                }
                Err(error) => {
                    // Whatever isn't supported in what was received can be something else
                    // than the right thing.
                    if let Unsupported(_) = error {
                        checks::refused(&error);
                    }
                    return Err(error);
                }
                result => return result,
            }
        }
        Err(refusal.expect("at least one recipe was tried"))
    }

    /// Realize the output natively with this recipe.
    fn fetch(
        &self,
        directory: &Path,
        pool: &Pool,
        fetcher: &mut Fetcher<'_>,
    ) -> Result<(LocalObject, FixedSource), BuildError> {
        let recipe = self.recipe.as_ref().map_err(|reason| {
            Unsupported(format!("fixed-output derivation {}: {reason}", self.drv))
        })?;
        if let Kind::Earlier(_) = &recipe.kind {
            return Err(self.failed("only an earlier build has this fetch"));
        }
        let go_proxy = fetcher.public_go_proxy;
        if !recipe.authorized(go_proxy) {
            return Err(unapproved(&self.drv));
        }
        if let Kind::Inline(bytes) = &recipe.kind {
            let object = self.write_inline(bytes, directory)?;
            return Ok((object, FixedSource::Download));
        }
        if !recipe.kind.sources().is_empty() {
            let path = directory.join(&self.out);
            let upstream = &mut fetcher.upstream;
            let mut ignored = None;
            match &recipe.kind {
                Kind::CargoVendorStaging(staging) => {
                    let matches = |path: &Path| self.matches(path);
                    cargo_vendor::realize(&self.drv, staging, pool, &path, &matches, upstream)?;
                }
                Kind::YarnClassic(deps) => {
                    yarn_classic::realize(&self.drv, deps, pool, &path, upstream)?;
                }
                Kind::GoModules(modules) => {
                    let policy = go_proxy.expect("authorized above");
                    if modules.is_download() {
                        // Only this hash covers some of the output.
                        self.recursive_pin()?;
                    }
                    ignored =
                        go_modules::realize(&self.drv, modules, pool, &path, policy, upstream)?;
                }
                Kind::MixDeps(deps) => {
                    let matches = |path: &Path| self.matches(path);
                    mix_deps::realize(&self.drv, deps, pool, &path, &matches, upstream)?;
                }
                Kind::SwiftPmDeps(deps) => {
                    ignored = swiftpm_deps::realize(&self.drv, deps, pool, &path, upstream)?;
                }
                _ => unreachable!("only dependency fetchers have sources"),
            }
            crate::output::canonicalize(&path)?;
            self.verify(&path).map_err(|error| match (error, ignored) {
                (BuildError::Fixed { drv, reason }, Some(ignored)) => BuildError::Fixed {
                    drv,
                    reason: format!("{reason}; {ignored}"),
                },
                (error, _) => error,
            })?;
            return Ok((
                LocalObject {
                    store_path: self.store_path(),
                    nar_hash: nix32(&nar_digest::<Sha256>(&path)?.into()),
                    path,
                    references: BTreeSet::new(),
                },
                FixedSource::Download,
            ));
        }
        if let Kind::Pypi(pypi) = &recipe.kind {
            let object = self.download_pypi(pypi, directory, &mut fetcher.upstream)?;
            return Ok((object, FixedSource::Download));
        }
        let mirrors = match &recipe.mirrors {
            Some(list) => match &list.source {
                MirrorSource::Inline(text) => parse_mirrors(text, list)?,
                MirrorSource::Input(_) => mirror_list(pool, list)?,
            },
            None => BTreeMap::new(),
        };
        let mut urls = recipe.urls(&self.drv, &mirrors)?;
        if let Kind::Git(git) = &recipe.kind {
            let url = urls
                .next()
                .ok_or_else(|| self.failed("no HTTPS URL to download"))?;
            let object = self.download_git(&url, git, directory, &mut fetcher.upstream)?;
            return Ok((object, FixedSource::Download));
        }
        let mut failure = None;
        let hosts = matches!(recipe.kind, Kind::GoModule(_)).then_some(PublicGoProxy::HOSTS);
        for url in urls {
            // A transport failure tries the next URL, as fetchurl does. Once
            // a response is accepted, any failure is final.
            match fetcher.upstream.get_from(&url, hosts) {
                Ok(body) => {
                    let object = self.download(body, &recipe.kind, directory)?;
                    return Ok((object, FixedSource::Download));
                }
                Err(source) => failure = Some(BuildError::fetch(&url, source)),
            }
        }
        Err(failure.unwrap_or_else(|| self.failed("no HTTPS URL to download")))
    }

    fn failed(&self, reason: &str) -> BuildError {
        BuildError::Fixed {
            drv: self.drv.clone(),
            reason: reason.into(),
        }
    }

    fn mismatch(&self) -> BuildError {
        self.failed(&format!("hash mismatch, expected {}", self.hash.sri()))
    }

    /// Install a signed cache object. A missing narinfo for this path is a
    /// miss. Every other failure, including a hash mismatch, is final.
    fn substitute(
        &self,
        client: &Client,
        fetch: &mut Transport<'_>,
        directory: &Path,
    ) -> Result<Option<LocalObject>, BuildError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let store_path = self.store_path();
            let narinfo = format!("{}.narinfo", &self.out[..32]);
            // A fixed output has no references, not even to itself. Check the
            // signed root metadata before any archive is requested. Refusing
            // any other narinfo stops the walk at the first dependency. The
            // installer resolves the root again, so it gets the exact bytes
            // checked here, never a second response.
            let mut root_info: Option<Vec<u8>> = None;
            let mut root_only = |key: &str| -> io::Result<Box<dyn Read + '_>> {
                if key != narinfo {
                    if key.ends_with(".narinfo") {
                        return Err(io::Error::other("fixed output has references"));
                    }
                    return fetch(key);
                }
                if root_info.is_none() {
                    // The client reads at most 64 KiB of a narinfo.
                    let mut bytes = Vec::new();
                    fetch(key)?.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
                    root_info = Some(bytes);
                }
                Ok(Box::new(io::Cursor::new(root_info.clone().unwrap())))
            };
            let resolved = match client.resolve(&store_path, &mut root_only) {
                Err(jdix_store::Error::Fetch { key, source })
                    if key == narinfo && source.kind() == io::ErrorKind::NotFound =>
                {
                    return Ok(None);
                }
                Err(jdix_store::Error::Fetch { key, .. })
                    if key.ends_with(".narinfo") && key != narinfo =>
                {
                    return Err(self.failed("cached output has references"));
                }
                result => result?,
            };
            if !matches!(resolved.as_slice(), [root] if root.references.is_empty()) {
                return Err(self.failed("cached output has references"));
            }
            let installed = client.install_verbatim(&store_path, directory, &mut root_only)?;
            let [item] = installed.as_slice() else {
                return Err(self.failed("cached output has references"));
            };
            if !item.object.references.is_empty() {
                return Err(self.failed("cached output has references"));
            }
            // jdix-store keeps a file object below its directory.
            let mut candidates = vec![item.path.clone()];
            if !item.path.symlink_metadata()?.is_symlink() {
                let file = item.path.join("file");
                if file.symlink_metadata().is_ok_and(|m| m.is_file()) {
                    candidates.insert(0, file);
                }
            }
            for path in candidates {
                if nix32(&nar_digest::<Sha256>(&path)?.into()) != item.object.nar_hash {
                    continue;
                }
                if !matches!(self.hash, Hash::Sha1(_) | Hash::Md5(_)) {
                    self.verify(&path)?;
                }
                return Ok(Some(LocalObject {
                    store_path,
                    nar_hash: item.object.nar_hash.clone(),
                    path,
                    references: BTreeSet::new(),
                }));
            }
            Err(BuildError::Output(item.path.clone()))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (client, fetch, directory);
            Ok(None)
        }
    }

    /// Check a local tree against the pinned output hash.
    fn verify(&self, path: &Path) -> Result<(), BuildError> {
        if !self.matches(path)? {
            return Err(self.mismatch());
        }
        Ok(())
    }

    /// Whether a local tree has the pinned output hash.
    fn matches(&self, path: &Path) -> Result<bool, BuildError> {
        self.pin().matches(path)
    }

    fn pin(&self) -> Pin {
        Pin {
            drv: self.drv.clone(),
            method: self.method,
            hash: self.hash,
        }
    }

    fn download(
        &self,
        body: Box<dyn Read + '_>,
        kind: &Kind,
        directory: &Path,
    ) -> Result<LocalObject, BuildError> {
        let path = directory.join(&self.out);
        match kind {
            Kind::File { executable } => {
                let mut file = fs::File::create_new(&path)?;
                let copied = io::copy(&mut body.take(MAX_FILE + 1), &mut file)?;
                file.sync_all()?;
                drop(file);
                if copied > MAX_FILE {
                    return Err(self.failed("download exceeds 1 GiB"));
                }
                set_mode(&path, if *executable { 0o555 } else { 0o444 })?;
                crate::output::canonicalize(&path)?;
                self.verify(&path)?;
            }
            Kind::Unpack(fetchzip) => {
                let Hash::Sha256(_) = self.hash else {
                    unreachable!("recipe requires SHA-256 for unpacked outputs")
                };
                let limits = TarballLimits::default();
                let max = max_archive(limits);
                let mut archive = Vec::new();
                body.take(max as u64 + 1).read_to_end(&mut archive)?;
                if archive.len() > max {
                    return Err(self.failed("download exceeds the archive limit"));
                }
                let sri = self.hash.sri();
                let unpacked = fetchzip.unpack(&archive, &sri, limits).map_err(|err| {
                    if err.kind() == io::ErrorKind::Unsupported {
                        Unsupported(format!("fixed-output derivation {}: {err}", self.drv))
                    } else {
                        self.failed(&err.to_string())
                    }
                })?;
                drop(archive);
                let tree = unpacked
                    .archive
                    .index()
                    .map_err(|err| self.failed(&err.to_string()))?;
                materialize(&tree, &path)?;
                crate::output::canonicalize(&path)?;
                // Check what landed on disk, not only the archive.
                self.verify(&path)
                    .map_err(|_| BuildError::Output(path.clone()))?;
            }
            Kind::Nar { xz } => {
                let limits = TarballLimits::default();
                let mut nar = Vec::new();
                body.take(limits.nar_bytes as u64 + 1)
                    .read_to_end(&mut nar)?;
                let archive = limits
                    .unpack_nar(nar, *xz)
                    .map_err(|err| self.failed(&err.to_string()))?;
                let tree = archive
                    .index()
                    .map_err(|err| self.failed(&err.to_string()))?;
                materialize(&tree, &path)?;
                crate::output::canonicalize(&path)?;
                self.verify(&path)?;
            }
            Kind::Patch(patch) => {
                let mut raw = Vec::new();
                body.take(MAX_PATCH + 1).read_to_end(&mut raw)?;
                if raw.len() as u64 > MAX_PATCH {
                    return Err(self.failed("download exceeds patch limit"));
                }
                let normalized = patch.normalize(&raw).map_err(|err| {
                    if err.kind() == io::ErrorKind::Unsupported {
                        Unsupported(format!("fixed-output derivation {}: {err}", self.drv))
                    } else {
                        self.failed(&err.to_string())
                    }
                })?;
                let mut file = fs::File::create_new(&path)?;
                file.write_all(&normalized)?;
                file.sync_all()?;
                drop(file);
                set_mode(&path, 0o444)?;
                crate::output::canonicalize(&path)?;
                self.verify(&path)?;
            }
            Kind::Unsign => {
                let mut signed = Vec::new();
                body.take(MAX_NUPKG + 1).read_to_end(&mut signed)?;
                if signed.len() as u64 > MAX_NUPKG {
                    return Err(self.failed("NuGet package exceeds 256 MiB"));
                }
                let mut file = fs::File::create_new(&path)?;
                file.write_all(
                    &nupkg::unsign(&signed).map_err(|err| self.failed(&err.to_string()))?,
                )?;
                file.sync_all()?;
                drop(file);
                set_mode(&path, 0o444)?;
                crate::output::canonicalize(&path)?;
                self.verify(&path)?;
            }
            Kind::Git(_) => unreachable!("git fetch outputs are handled in fill"),
            Kind::Inline(_) => unreachable!("inline fixed outputs are handled in fill"),
            Kind::Earlier(_)
            | Kind::CargoVendorStaging(_)
            | Kind::YarnClassic(_)
            | Kind::GoModules(_)
            | Kind::MixDeps(_)
            | Kind::SwiftPmDeps(_) => {
                unreachable!("dependency fetcher outputs are handled in fill")
            }
            Kind::Pypi(_) => unreachable!("pypi outputs are handled in fill"),
            Kind::GoModule(module) => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                {
                    let nar = module
                        .nar(body)
                        .map_err(|err| self.failed(&err.to_string()))?;
                    let store_path = self.store_path();
                    let installed = jdix_store::install_fixed_nar_verbatim(
                        directory,
                        &store_path,
                        self.recursive_pin()?,
                        &nar,
                    )
                    .map_err(|err| self.failed(&err.to_string()))?;
                    return Ok(LocalObject {
                        store_path,
                        path: installed.path,
                        nar_hash: installed.nar_hash,
                        references: BTreeSet::new(),
                    });
                }
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                {
                    let _ = (body, module);
                    return Err(Unsupported("public Go proxy fixed outputs".into()));
                }
            }
        }
        Ok(LocalObject {
            store_path: self.store_path(),
            nar_hash: nix32(&nar_digest::<Sha256>(&path)?.into()),
            path,
            references: BTreeSet::new(),
        })
    }

    fn download_git(
        &self,
        url: &str,
        git: &GitCheckout,
        directory: &Path,
        upstream: &mut Upstream<'_>,
    ) -> Result<LocalObject, BuildError> {
        let Upstream::Send(send) = upstream else {
            return Err(Unsupported(format!(
                "fixed-output derivation {}: git fetch outputs require Fetcher::with_requests",
                self.drv
            )));
        };
        let Hash::Sha256(_) = self.hash else {
            unreachable!("recipe requires SHA-256 for fetchgit outputs")
        };
        let limits = TarballLimits {
            nar_bytes: LargeSource::MAX_NAR,
            ..TarballLimits::default()
        };
        let sri = self.hash.sri();
        let archive = crate::sources::fetch_git_fixed(
            &mut |request| send(request),
            url,
            &git.rev,
            git.checkout,
            Some(&sri),
            limits,
            &self.drv,
        )?;
        let path = directory.join(&self.out);
        let tree = archive
            .index()
            .map_err(|err| self.failed(&err.to_string()))?;
        materialize(&tree, &path)?;
        crate::output::canonicalize(&path)?;
        // Check what landed on disk, not only the archive.
        self.verify(&path)
            .map_err(|_| BuildError::Output(path.clone()))?;
        Ok(LocalObject {
            store_path: self.store_path(),
            nar_hash: nix32(&nar_digest::<Sha256>(&path)?.into()),
            path,
            references: BTreeSet::new(),
        })
    }

    fn write_inline(&self, bytes: &[u8], directory: &Path) -> Result<LocalObject, BuildError> {
        let path = directory.join(&self.out);
        let mut file = fs::File::create_new(&path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        set_mode(&path, 0o444)?;
        crate::output::canonicalize(&path)?;
        self.verify(&path)?;
        Ok(LocalObject {
            store_path: self.store_path(),
            nar_hash: nix32(&nar_digest::<Sha256>(&path)?.into()),
            path,
            references: BTreeSet::new(),
        })
    }

    fn download_pypi(
        &self,
        pypi: &PypiFetch,
        directory: &Path,
        upstream: &mut Upstream<'_>,
    ) -> Result<LocalObject, BuildError> {
        let mut predicted_err = None;
        if let Some(url) = &pypi.predicted_url {
            match upstream.get(url) {
                Ok(body) => {
                    return self.download(body, &Kind::File { executable: false }, directory);
                }
                Err(source) => {
                    predicted_err = Some(BuildError::fetch(url, source));
                }
            }
        }
        let Some(lookup) = &pypi.lookup else {
            return Err(predicted_err.unwrap_or_else(|| self.failed("no HTTPS URL to download")));
        };
        let url = pypi::resolve_url(&self.drv, lookup, upstream)?;
        let body = upstream
            .get(&url)
            .map_err(|source| BuildError::fetch(&url, source))?;
        self.download(body, &Kind::File { executable: false }, directory)
    }
}

/// Whether the transport may be asked for `url`: HTTPS with a host and no
/// credentials, whitespace or control characters.
pub(crate) fn downloadable(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    valid_authority(authority) && !has_blank(url)
}

/// Whether `text` has a character that no URL has.
fn has_blank(text: &str) -> bool {
    text.bytes()
        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// A host name or bracketed IPv6 address, then an optional decimal port. User
/// information (credentials) is not allowed.
fn valid_authority(authority: &str) -> bool {
    let (host, port) = match authority.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((ip, port)) => (ip.parse::<std::net::Ipv6Addr>().is_ok(), port),
            None => return false,
        },
        None => {
            let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
            (
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b)),
                port,
            )
        }
    };
    // An empty port after the colon means the default, as in RFC 3986.
    let port = match port.strip_prefix(':') {
        None => port.is_empty(),
        Some("") => true,
        Some(digits) => {
            digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u16>().is_ok_and(|port| port > 0)
        }
    };
    host && port
}

fn reserve(directory: &Path) -> Result<(), BuildError> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(directory) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(BuildError::Occupied(directory.into()))
        }
        result => Ok(result?),
    }
}

/// Empty a reserved directory, with the private state beside it, for another
/// recipe. The directory itself stays, as it is the reservation: another build
/// could take a new one first. Links are removed, not followed.
fn clear(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        remove_tree(&entry?.path())?;
    }
    remove_state(directory)
}

/// Remove the private state that jdix-store keeps beside `directory`, if any.
fn remove_state(directory: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    remove_tree(&jdix_store::state_directory(directory)?)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = directory;
    Ok(())
}

fn file_digest<D: Digest>(file: &mut fs::File) -> io::Result<sha2::digest::Output<D>> {
    let mut hash = D::new();
    io::copy(file, &mut DigestWriter(&mut hash))?;
    Ok(hash.finalize())
}

fn executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Most bytes of a compressed or plain archive that unpacks within `limits`.
pub(super) fn max_archive(limits: TarballLimits) -> usize {
    // The decoder's own budget: contents, plus up to 4 KiB of headers,
    // extension records and padding per entry. A plain tar of small files can
    // be several times its NAR. Allow 1/64 more and 1 MiB for incompressible
    // blocks.
    let decoded = limits.nar_bytes + limits.entries * (4 << 10) + (64 << 10);
    decoded + decoded / 64 + (1 << 20)
}

/// Write a verified tree below `root`. Names and link targets come from the
/// archive and are used as raw bytes. Links are created, never followed.
/// The index only holds canonical names, never `.`, `..` or an empty name.
/// The caller canonicalizes the whole output once it is complete.
pub(super) fn materialize(tree: &LargeSource<'_>, root: &Path) -> Result<(), BuildError> {
    use jdix_store::source::Entry;
    #[cfg(unix)]
    fn os(bytes: &[u8]) -> Result<&std::ffi::OsStr, BuildError> {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    fn os(bytes: &[u8]) -> Result<&std::ffi::OsStr, BuildError> {
        std::str::from_utf8(bytes)
            .map(std::ffi::OsStr::new)
            .map_err(|_| Unsupported("non-UTF-8 name in an unpacked source".into()))
    }
    // Entries come in byte order, so every parent directory exists first.
    let mut reader = jdix_store::source::ContentsReader::new();
    for (relative, entry) in tree.entries() {
        let path = if relative.is_empty() {
            root.to_owned()
        } else {
            root.join(os(relative)?)
        };
        match entry {
            Entry::Directory => fs::create_dir(&path)?,
            Entry::Regular {
                contents,
                executable,
            } => {
                let mut file = fs::File::create_new(&path)?;
                reader.each(&contents, |bytes| file.write_all(bytes))?;
                drop(file);
                set_mode(&path, if executable { 0o555 } else { 0o444 })?;
            }
            Entry::Symlink { target } => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(os(target)?, &path)?;
                #[cfg(not(unix))]
                {
                    let _ = target;
                    return Err(Unsupported("symlinks in an unpacked source".into()));
                }
            }
        }
    }
    Ok(())
}

/// Read the bound mirrors list.
fn mirror_list(
    pool: &Pool,
    list: &MirrorList,
) -> Result<BTreeMap<String, Vec<String>>, BuildError> {
    let name = &list.name;
    let object = pool
        .get(name)
        .ok_or_else(|| Invalid(format!("missing mirrors list {STORE}{name}")))?;
    let text = read_list(&object.path)
        .map_err(|_| Invalid(format!("unsupported mirrors list {STORE}{name}")))?;
    parse_mirrors(&text, list)
}

/// The contents of a mirrors list at `path`, if it is a readable file of at
/// most [MAX_MIRRORS] bytes. A link is not followed: its target is a path of the
/// logical store, which is not the private one.
pub(crate) fn read_list(path: &Path) -> io::Result<Vec<u8>> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("mirrors list is not a regular file"));
    }
    let mut text = Vec::new();
    fs::File::open(path)?
        .take(MAX_MIRRORS + 1)
        .read_to_end(&mut text)?;
    if text.len() as u64 > MAX_MIRRORS {
        return Err(io::Error::other("mirrors list too large"));
    }
    Ok(text)
}

/// Words that need no shell quoting, so they are plain URLs.
fn plain_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b",._+:@%/-".contains(&b))
}

/// Whether URLs that start with a mirror's base can be downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Host {
    /// None, whatever follows.
    Never,
    /// It depends on what follows, as the base ends before its host does.
    Open,
    /// All that have no blank in what follows.
    Whole,
}

/// The [Host] of a base that is a [plain_word], so that [downloadable] need not
/// look at each file of each mirror.
fn mirror_host(base: &str) -> Host {
    const SCHEME: &str = "https://";
    let Some(rest) = base.strip_prefix(SCHEME) else {
        return if SCHEME.starts_with(base) {
            Host::Open
        } else {
            Host::Never
        };
    };
    match rest.split_once(['/', '?', '#']) {
        None => Host::Open,
        Some((authority, _)) if valid_authority(authority) => Host::Whole,
        Some(_) => Host::Never,
    }
}

/// Parse the mirrors list `list` from its contents, without the mirrors that
/// nothing can be downloaded from.
fn parse_mirrors(
    text: &[u8],
    list: &MirrorList,
) -> Result<BTreeMap<String, Vec<String>>, BuildError> {
    let mut sites = parse_mirror_sites(text, list)?;
    for bases in sites.values_mut() {
        bases.retain(|base| mirror_host(base) != Host::Never);
    }
    Ok(sites)
}

/// Parse the mirrors list `list` from its contents. nixpkgs writes
/// `declare -a _mirror_<site>=(...)` lines with `lib.toShellVars`. Only
/// unquoted words are accepted.
fn parse_mirror_sites(
    text: &[u8],
    list: &MirrorList,
) -> Result<BTreeMap<String, Vec<String>>, BuildError> {
    let bad = || Invalid(format!("unsupported mirrors list {STORE}{}", list.name));
    // A list that is not UTF-8 is as unusable as a malformed one, so a
    // sibling with the same output can still be fetched instead.
    let text = std::str::from_utf8(text).map_err(|_| bad())?;
    if text.len() as u64 > MAX_MIRRORS {
        return Err(bad());
    }
    if let ListFormat::Lines = list.format {
        // `while read -r mirror` strips blanks around each line and never
        // reaches a final line without a newline.
        let mut bases = Vec::new();
        for line in text.split_inclusive('\n').filter(|l| l.ends_with('\n')) {
            let line = line[..line.len() - 1].trim_matches([' ', '\t']);
            if line.is_empty() {
                continue;
            }
            if !plain_word(line) {
                return Err(bad());
            }
            bases.push(format!("{line}/"));
        }
        return Ok(BTreeMap::from([(LINES_SITE.to_owned(), bases)]));
    }
    if let ListFormat::NixpkgsLegacy = list.format {
        let mut sites = BTreeMap::new();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let (site, raw) = line.split_once('=').ok_or_else(bad)?;
            if site.is_empty() || !site.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(bad());
            }
            let words: Vec<String> =
                if let Some(quoted) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                    if quoted.contains('\'') {
                        return Err(bad());
                    }
                    quoted.split(' ').map(str::to_owned).collect()
                } else {
                    vec![raw.to_owned()]
                };
            if !words.iter().all(|word| plain_word(word)) {
                return Err(bad());
            }
            sites.insert(site.to_owned(), words);
        }
        return Ok(sites);
    }
    let mut sites = BTreeMap::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let (site, words) = line
            .strip_prefix("declare -a _mirror_")
            .and_then(|rest| rest.split_once("=("))
            .and_then(|(site, rest)| Some((site, rest.strip_suffix(')')?)))
            .ok_or_else(bad)?;
        let words: Vec<String> = words.split(' ').map(str::to_owned).collect();
        // Words that needed shell quoting are not plain URLs.
        if !words.iter().all(|word| plain_word(word)) {
            return Err(bad());
        }
        sites.insert(site.to_owned(), words);
    }
    Ok(sites)
}

/// fetchzip's `postFetch` before the temporary file name.
const FETCHZIP_HEAD: &str =
    "unpackDir=\"$TMPDIR/unpack\"\nmkdir \"$unpackDir\"\ncd \"$unpackDir\"\n\nrenamed=\"$TMPDIR/";
/// The rest of it with `stripRoot = true` and no extra `postFetch`, since
/// nixpkgs 725f4bc5b (December 2022).
const FETCHZIP_TAIL: &str = "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nchmod -R +w \"$unpackDir\"\nif [ $(ls -A \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && ls -A)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\n\nchmod 755 \"$out\"\n";
/// The rest of it in earlier revisions of nixpkgs'
/// `pkgs/build-support/fetchzip/default.nix`, again with `stripRoot = true`
/// and an empty `extraPostFetch`. They list the archive without hidden names.
/// The `chmod` calls do not change what a NAR records.
const FETCHZIP_OLD_TAILS: &[&str] = &[
    // NixOS 18.09 to 20.09.
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n",
    // 4a5c49363 (November 2020).
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\nchmod -R a-w \"$out\"\n",
    // 1f6d75009 (December 2020).
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\nchmod -R a-w \"$out\"\nchmod u+w \"$out\"\n",
    // dcb6103bf (February 2021).
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\n\n# Remove write permissions for files unpacked with write bits set\n# Fixes https://github.com/NixOS/nixpkgs/issues/38649\n#\n# However, we should (for the moment) retain write permission on the directory\n# itself, to avoid tickling https://github.com/NixOS/nix/issues/4295 in\n# single-user Nix installations. This is because in sandbox mode we'll try to\n# move the path, and if we don't have write permissions on the directory,\n# then we can't update the \"..\" entry.\nchmod -R a-w \"$out\"\nchmod u+w \"$out\"\n",
    // 2b94e5d93, NixOS 21.05.
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\nchmod 755 \"$out\"\n",
    // NixOS 21.11.
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nchmod -R +w \"$unpackDir\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\nchmod 755 \"$out\"\n",
    // NixOS 22.05 and 22.11.
    "\"\nmv \"$downloadedFile\" \"$renamed\"\nunpackFile \"$renamed\"\nchmod -R +w \"$unpackDir\"\nif [ $(ls \"$unpackDir\" | wc -l) != 1 ]; then\n  echo \"error: zip file must contain a single file or directory.\"\n  echo \"hint: Pass stripRoot=false; to fetchzip to assume flat list of files.\"\n  exit 1\nfi\nfn=$(cd \"$unpackDir\" && echo *)\nif [ -f \"$unpackDir/$fn\" ]; then\n  mkdir $out\nfi\nmv \"$unpackDir/$fn\" \"$out\"\n\n\nchmod 755 \"$out\"\n",
];

/// Recognize one of the exact scripts above.
fn parse_fetchzip(script: &str) -> Option<Fetchzip> {
    let rest = script.strip_prefix(FETCHZIP_HEAD)?;
    let (name, skip_hidden) = match rest.strip_suffix(FETCHZIP_TAIL) {
        Some(name) => (name, false),
        None => {
            let mut names = FETCHZIP_OLD_TAILS
                .iter()
                .filter_map(|tail| rest.strip_suffix(tail));
            (names.next()?, true)
        }
    };
    // The name is the end of the URL. GitLab archives have a query.
    let plain = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-=,@%?".contains(&b));
    // As in nixpkgs' unpackFile, the name alone selects `unzip`.
    plain.then(|| Fetchzip {
        zip: name.ends_with(".zip"),
        skip_hidden,
    })
}

/// Exact `buildCommand` written by nixpkgs' `writeTextFile` (`writeText`),
/// with `printf` (current nixpkgs) or `echo -n` (older nixpkgs). NixOS 24.05
/// to 25.11 write the destination into the command, and `''` is an empty one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const WRITE_TEXT_BUILD_COMMANDS: &[&str] = &[
    "target=$out$destination\nmkdir -p \"$(dirname \"$target\")\"\n\nif [ -e \"$textPath\" ]; then\n  mv \"$textPath\" \"$target\"\nelse\n  printf \"%s\" \"$text\" > \"$target\"\nfi\n\nif [ -n \"$executable\" ]; then\n  chmod +x \"$target\"\nfi\n\neval \"$checkPhase\"\n",
    "target=$out$destination\nmkdir -p \"$(dirname \"$target\")\"\n\nif [ -e \"$textPath\" ]; then\n  mv \"$textPath\" \"$target\"\nelse\n  echo -n \"$text\" > \"$target\"\nfi\n\nif [ -n \"$executable\" ]; then\n  chmod +x \"$target\"\nfi\n\neval \"$checkPhase\"\n",
    "target=$out''\nmkdir -p \"$(dirname \"$target\")\"\n\nif [ -e \"$textPath\" ]; then\n  mv \"$textPath\" \"$target\"\nelse\n  echo -n \"$text\" > \"$target\"\nfi\n\nif [ -n \"$executable\" ]; then\n  chmod +x \"$target\"\nfi\n\neval \"$checkPhase\"\n",
];

/// Extract the static file contents of a pure nixpkgs `writeText` derivation
/// (`writeTextFile` with empty `destination`, non-executable, empty `checkPhase`)
/// without running a builder. Only used to read candidate mirror URLs for a
/// hash-pinned fixed-output derivation.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn write_text_mirrors(drv: &Value, output: &str) -> Option<Vec<u8>> {
    if output != "out" {
        return None;
    }
    let obj = drv.as_object()?;
    if obj.get("version").and_then(Value::as_u64) != Some(4) {
        return None;
    }
    let outputs = obj.get("outputs").and_then(Value::as_object)?;
    if outputs.len() != 1 || !outputs.contains_key("out") {
        return None;
    }
    let builder = obj.get("builder").and_then(Value::as_str)?;
    let shell = builder.strip_prefix(STORE).and_then(|rest| {
        rest.strip_suffix("/bin/bash")
            .or_else(|| rest.strip_suffix("/bin/sh"))
    })?;
    if check_name(shell).is_err() {
        return None;
    }
    let args = obj.get("args").and_then(Value::as_array)?;
    let (wrapper, script) = match args.as_slice() {
        [flag, script] if flag.as_str() == Some("-e") => {
            (None, script.as_str()?.strip_prefix(STORE)?)
        }
        [flag, wrapper, script] if flag.as_str() == Some("-e") => {
            let wrapper = wrapper.as_str()?.strip_prefix(STORE)?;
            if !wrapper.ends_with("-source-stdenv.sh") || check_name(wrapper).is_err() {
                return None;
            }
            (Some(wrapper), script.as_str()?.strip_prefix(STORE)?)
        }
        _ => return None,
    };
    if !script.ends_with("-default-builder.sh") || check_name(script).is_err() {
        return None;
    }
    let srcs = obj
        .get("inputs")
        .and_then(|inputs| inputs.get("srcs"))
        .and_then(Value::as_array)?;
    let has_src = |name: &str| srcs.iter().any(|src| src.as_str() == Some(name));
    if !has_src(script) || wrapper.is_some_and(|w| !has_src(w)) {
        return None;
    }
    let attrs = match obj.get("structuredAttrs") {
        Some(Value::Object(attrs)) => attrs,
        Some(Value::Null) | None => obj.get("env").and_then(Value::as_object)?,
        Some(_) => return None,
    };
    let build_command = attrs.get("buildCommand").and_then(Value::as_str)?;
    if !WRITE_TEXT_BUILD_COMMANDS.contains(&build_command) {
        return None;
    }
    let is_empty_str = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    };
    let is_false = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    };
    if !is_empty_str("destination")
        || !is_false("executable")
        || !is_empty_str("checkPhase")
        || !is_empty_str("textPath")
        || !is_empty_str("buildCommandPath")
    {
        return None;
    }
    let text = attrs.get("text").and_then(Value::as_str)?;
    if text.len() as u64 > MAX_MIRRORS {
        return None;
    }
    Some(text.as_bytes().to_vec())
}

/// Resolve a mirrors list path to a declared `Input::Source` or `Input::Output`,
/// using pre-extracted inline text when provided.
fn resolve_mirror_list(
    list_path: &str,
    format: ListFormat,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
    inline_mirrors: &InlineMirrors,
) -> Option<MirrorList> {
    let name = list_path
        .strip_prefix(STORE)
        .filter(|name| check_name(name).is_ok())?;
    let source = Input::Source(name.to_owned());
    let input = if inputs.contains(&source) {
        source
    } else {
        inputs
            .iter()
            .find(|input| {
                matches!(input, Input::Output { .. })
                    && input_outputs.get(*input).map(String::as_str) == Some(name)
            })
            .cloned()?
    };
    let source = match inline_mirrors.get(&input) {
        Some((expected, bytes)) if expected == name => MirrorSource::Inline(bytes.clone()),
        _ => MirrorSource::Input(input),
    };
    Some(MirrorList {
        source,
        name: name.to_owned(),
        format,
    })
}

/// Recognize nixpkgs' `fetchurl` and `fetchzip` from their structured
/// attributes. Anything that could change what is downloaded is unsupported.
fn recipe(
    attrs: &Map<String, Value>,
    method: Method,
    hash: Hash,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
    inline_mirrors: &InlineMirrors,
) -> Result<Recipe, String> {
    let flag = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{key} is not a boolean")),
    };
    let string = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(value)) => Ok(value.as_str()),
        Some(_) => Err(format!("{key} is not a string")),
    };
    let mut urls = attrs
        .get("urls")
        .and_then(Value::as_array)
        .ok_or("unsupported fetcher without fetchurl's urls")?
        .iter()
        .map(|url| url.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .filter(|urls| !urls.is_empty())
        .ok_or("urls must be a nonempty list of strings")?;
    // A recipe that could never reach the transport is not a native fetcher,
    // so a sibling with the same output, or the binary cache, is used instead.
    // A mirror:// URL counts: its list is read only when fetching.
    if !urls
        .iter()
        .any(|url| downloadable(url) || url.starts_with("mirror://"))
    {
        return Err("no HTTPS or mirror:// URL to download".into());
    }
    let no_list = match attrs.get("curlOptsList") {
        None | Some(Value::Null) => true,
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    };
    if !string("curlOpts")?.is_empty() || !no_list {
        return Err("curl options are unsupported".into());
    }
    if !string("netrcPhase")?.is_empty() {
        return Err("netrcPhase is unsupported".into());
    }
    if flag("showURLs")? {
        return Err("showURLs is unsupported".into());
    }
    let declared = match string("outputHashMode")? {
        "" => method,
        "flat" => Method::Flat,
        "recursive" | "nar" => Method::Nar,
        other => return Err(format!("outputHashMode {other} is unsupported")),
    };
    if declared != method {
        return Err("outputHashMode disagrees with the output".into());
    }
    let executable = flag("executable")?;
    let to_temp = flag("downloadToTemp")?;
    let post_fetch = string("postFetch")?;
    let tools: Vec<&str> = match attrs.get("nativeBuildInputs") {
        Some(Value::Array(tools)) => tools.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(tools)) => tools.split_ascii_whitespace().collect(),
        _ => Vec::new(),
    };
    let kind = if post_fetch.is_empty() && !to_temp {
        if executable && method == Method::Flat {
            return Err("a flat output cannot be executable".into());
        }
        Kind::File { executable }
    } else if to_temp
        && let Some(fetchzip) = parse_fetchzip(post_fetch)
        && method == Method::Nar
        && !executable
        && !matches!(attrs.get("stripRoot"), Some(Value::Bool(false)))
    {
        if !matches!(hash, Hash::Sha256(_)) {
            return Err("fetchzip with a non-SHA-256 hash is unsupported".into());
        }
        Kind::Unpack(fetchzip)
    } else if !to_temp
        && !executable
        && method == Method::Flat
        && let Some(patch) = FetchPatch::parse(post_fetch, string("outputHash")?, &tools)
    {
        Kind::Patch(patch)
    } else if to_temp && !executable && method == Method::Flat && nupkg::is_unsign(post_fetch) {
        Kind::Unsign
    } else {
        return Err("postFetch is unsupported".into());
    };
    let mirrors = if urls.iter().any(|url| url.starts_with("mirror://")) {
        let (attr_name, list, format) = match (string("mirrorsListFile")?, string("mirrorsFile")?) {
            (list, _) if !list.is_empty() => ("mirrorsListFile", list, ListFormat::Nixpkgs),
            (_, list) if !list.is_empty() => ("mirrorsFile", list, ListFormat::NixpkgsLegacy),
            _ => ("mirrorsListFile", "", ListFormat::Nixpkgs),
        };
        if list.is_empty() {
            urls.retain(|url| !url.starts_with("mirror://"));
            if !urls.iter().any(|url| downloadable(url)) {
                return Err("mirror:// URLs need mirrorsListFile".into());
            }
            None
        } else {
            Some(
                resolve_mirror_list(list, format, inputs, input_outputs, inline_mirrors)
                    .ok_or_else(|| format!("mirror:// URLs need {attr_name} among the inputs"))?,
            )
        }
    } else {
        None
    };
    Ok(Recipe {
        urls,
        mirrors,
        kind,
        fallback: false,
    })
}

/// Recognize Nix's own downloader, which `<nix/fetchurl.nix>` and pinning tools
/// use. It gets the variables of the derivation, of which it reads `url`,
/// `unpack` and `executable`, where only `1` means yes. Others, such as `urls`,
/// change nothing (seen with Nix 2.36). It has no program that could run.
fn builtin_fetchurl(
    json: &Json,
    method: Method,
    inputs: &BTreeSet<Input>,
) -> Option<Result<Recipe, String>> {
    (json.builder == "builtin:fetchurl").then(|| {
        let unsupported = |what: &str| Err(format!("builtin:fetchurl {what} is unsupported"));
        if json.system != "builtin" {
            return unsupported("for another system than builtin");
        }
        if json.structured_attrs.is_some() {
            return unsupported("with structured attributes");
        }
        if !json.args.is_empty() || !inputs.is_empty() {
            return unsupported("with arguments or inputs");
        }
        let env = &json.env;
        for key in ["impure", "__impure", "passAsFile"] {
            if env.get(key).is_some_and(|value| !value.is_empty()) {
                return unsupported(&format!("with {key}"));
            }
        }
        let flag = |key: &str| match env.get(key).map(String::as_str) {
            None | Some("") => Ok(false),
            Some("1") => Ok(true),
            Some(_) => Err(format!("{key} is not a boolean")),
        };
        let (unpack, executable) = (flag("unpack")?, flag("executable")?);
        if method == Method::Flat && (unpack || executable) {
            return Err("a flat output cannot be executable or unpacked".into());
        }
        // Never a mirror or a cache of downloads that the derivation doesn't name.
        let url = env.get("url").map_or("", String::as_str);
        if !downloadable(url) {
            return Err("no HTTPS URL to download".into());
        }
        Ok(Recipe {
            urls: vec![url.to_owned()],
            mirrors: None,
            kind: match unpack {
                // A NAR has its own executable bits.
                true => Kind::Nar {
                    xz: url.ends_with(".xz"),
                },
                false => Kind::File { executable },
            },
            fallback: false,
        })
    })
}

/// The `preFetch` of zon2nix. Git then reads attributes from its built-in empty
/// tree instead of any `.gitattributes`, which leaves every file as committed.
const FETCHGIT_WITHOUT_ATTRIBUTES: &str = "\
export GIT_ATTR_SOURCE=4b825dc642cb6eb9a060e54bf8d69288fbee4904
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.autocrlf GIT_CONFIG_VALUE_0=false
";

/// Reviewed `pkgs/build-support/fetchgit/builder.sh` scripts of nixpkgs, by
/// their store base names, which fix their contents.
const FETCHGIT_BUILDERS: &[&str] = &[
    "h445hjgw9yqxc3yib4pd8flhpr22adjb-builder.sh",
    "r4whwz1dpqr6v5m9mg47p5vxy1569c6r-builder.sh",
    "hp6761c4asihqvwzsskbnp6p31dfk28n-builder.sh",
    "063pigdvqdf6fmbiw3mvv8mra2vjawz5-builder.sh",
    "xxg9kd7aff05wp4dhxm786g1v21c8vpa-builder.sh",
    "04f92ky9rhwgfx8wq7n5844sgl71qg4h-builder.sh",
    "40n52vx5n5xhscid88l8gzp6nhvpwg4z-builder.sh",
    "g9q326ika8akabxzml778da630a9vd2a-builder.sh",
    "qkmrvp7kijcp8ky6isxkmxxbbsljhxmg-builder.sh",
    "v7wqh83pzn39kjx6pdfixwyqlbmsqid3-builder.sh",
    "q6s7g5chcr4pybil3qxxhmm4mrr70995-builder.sh",
    "f16y4iaj8w3pnpbggcq7yc9bjq16rqpq-builder.sh",
    "8jila4w19nb5sflkkzgh9qpva1d7wyhd-builder.sh",
    "ydhgjgfz4g9absksiz11k9rlxclgilcn-builder.sh",
];

fn is_fetchgit_builder(json: &Json, fetcher: Option<&str>, inputs: &BTreeSet<Input>) -> bool {
    let Some(script) = stdenv_script(json, "-builder.sh", inputs) else {
        return false;
    };
    if !FETCHGIT_BUILDERS.contains(&script) {
        return false;
    }
    fetcher
        .and_then(|fetcher| fetcher.strip_prefix(STORE))
        .is_some_and(|name| {
            name.ends_with("-nix-prefetch-git")
                && check_name(name).is_ok()
                && inputs.contains(&Input::Source(name.to_owned()))
        })
}

/// Recognize nixpkgs' `fetchgit` before it used structured attributes, from
/// its environment. A flag is `1` or empty, and an unset option is empty.
fn unstructured_fetchgit(
    json: &Json,
    method: Method,
    hash: Hash,
    inputs: &BTreeSet<Input>,
) -> Option<Result<Recipe, String>> {
    let env = &json.env;
    if !is_fetchgit_builder(json, env.get("fetcher").map(String::as_str), inputs) {
        return None;
    }
    Some((|| {
        if env.get("passAsFile").is_some_and(|names| !names.is_empty()) {
            return Err("passAsFile is unsupported".into());
        }
        // Git reads its own settings from the environment. nixpkgs sets only
        // the certificate file.
        if env
            .keys()
            .any(|key| key.starts_with("GIT_") && key != "GIT_SSL_CAINFO")
        {
            return Err("custom fetchgit env is unsupported".into());
        }
        let mut attrs = Map::new();
        for (key, value) in env {
            let value = match key.as_str() {
                "leaveDotGit" | "deepClone" | "fetchLFS" | "fetchTags" | "nonConeMode"
                | "fetchSubmodules" => Value::Bool(match value.as_str() {
                    "" => false,
                    "1" => true,
                    _ => return Err(format!("{key} is not a boolean")),
                }),
                // The structured form's own variables, not a setting here.
                "env" => return Err("custom fetchgit env is unsupported".into()),
                _ => Value::from(value.as_str()),
            };
            attrs.insert(key.clone(), value);
        }
        fetchgit_recipe(&attrs, method, hash)
    })())
}

/// Read the settings of nixpkgs' `fetchgit`. Anything that would alter the
/// tree or depend on unpinned repository state fails closed.
fn fetchgit_recipe(
    attrs: &Map<String, Value>,
    method: Method,
    hash: Hash,
) -> Result<Recipe, String> {
    let flag = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(format!("{key} is not a boolean")),
    };
    let string = |key: &str| match attrs.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(value)) => Ok(value.as_str()),
        Some(_) => Err(format!("{key} is not a string")),
    };
    if method != Method::Nar {
        return Err("fetchgit requires a recursive output".into());
    }
    if !matches!(hash, Hash::Sha256(_)) {
        return Err("fetchgit with a non-SHA-256 hash is unsupported".into());
    }
    let declared = match string("outputHashMode")? {
        "" => method,
        "flat" => Method::Flat,
        "recursive" | "nar" => Method::Nar,
        other => return Err(format!("outputHashMode {other} is unsupported")),
    };
    if declared != method {
        return Err("outputHashMode disagrees with the output".into());
    }
    let url = attrs
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or("url must be a nonempty string")?;
    if !downloadable(url) {
        return Err("no HTTPS URL to download".into());
    }
    let rev = attrs
        .get("rev")
        .and_then(Value::as_str)
        .ok_or("rev must be a nonempty string")?;
    crate::sources::check_fetchgit_rev(rev)?;
    if flag("leaveDotGit")? || !string("NIX_PREFETCH_GIT_LEAVE_DOT_GIT")?.is_empty() {
        return Err("leaveDotGit is unsupported".into());
    }
    if flag("deepClone")? || !string("NIX_PREFETCH_GIT_DEEP_CLONE")?.is_empty() {
        return Err("deepClone is unsupported".into());
    }
    if flag("fetchLFS")? {
        return Err("fetchLFS is unsupported".into());
    }
    if flag("fetchTags")? {
        return Err("fetchTags is unsupported".into());
    }
    if flag("nonConeMode")? {
        return Err("nonConeMode is unsupported".into());
    }
    let fetch_submodules = flag("fetchSubmodules")?;
    match attrs.get("sparseCheckout") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.is_empty() => {}
        Some(Value::String(text)) if text.is_empty() => {}
        Some(Value::Array(_) | Value::String(_)) => {
            return Err("sparseCheckout is unsupported".into());
        }
        Some(_) => return Err("sparseCheckout must be a list or string".into()),
    }
    if !string("sparseCheckoutText")?.is_empty() {
        return Err("sparseCheckout is unsupported".into());
    }
    if !string("rootDir")?.is_empty() {
        return Err("rootDir is unsupported".into());
    }
    if !string("branchName")?.is_empty() || !string("NIX_PREFETCH_GIT_BRANCH_NAME")?.is_empty() {
        return Err("branchName is unsupported".into());
    }
    let attributes = match string("preFetch")? {
        "" => true,
        FETCHGIT_WITHOUT_ATTRIBUTES if !fetch_submodules => false,
        _ => return Err("preFetch is unsupported".into()),
    };
    if !string("postFetch")?.is_empty() {
        return Err("postFetch is unsupported".into());
    }
    if !string("postCheckout")?.is_empty() || !string("NIX_PREFETCH_GIT_CHECKOUT_HOOK")?.is_empty()
    {
        return Err("postCheckout is unsupported".into());
    }
    if !string("netrcPhase")?.is_empty() || !string("postHook")?.is_empty() {
        return Err("netrcPhase is unsupported".into());
    }
    if !string("gitConfigFile")?.is_empty() {
        return Err("gitConfigFile is unsupported".into());
    }
    match attrs.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(env)) => {
            for (key, value) in env {
                match (key.as_str(), value) {
                    ("NIX_PREFETCH_GIT_CHECKOUT_HOOK", Value::String(hook)) if hook.is_empty() => {}
                    ("NIX_PREFETCH_GIT_CHECKOUT_HOOK", Value::String(_)) => {
                        return Err("postCheckout is unsupported".into());
                    }
                    _ => return Err("custom fetchgit env is unsupported".into()),
                }
            }
        }
        Some(_) => return Err("env is not an attribute set".into()),
    }
    Ok(Recipe {
        urls: vec![url.to_owned()],
        mirrors: None,
        kind: Kind::Git(GitCheckout {
            rev: rev.to_owned(),
            checkout: crate::sources::Checkout {
                submodules: fetch_submodules,
                attributes,
            },
        }),
        fallback: false,
    })
}

/// Whether `json` runs `script`, a bound source whose base name ends with
/// `suffix`, through bash or sh—either via stdenv's 3-argument
/// `source-stdenv.sh` wrapper or the legacy 2-argument `["-e", script]` form.
/// Returns the script's base name.
fn stdenv_script<'j>(json: &'j Json, suffix: &str, inputs: &BTreeSet<Input>) -> Option<&'j str> {
    let shell = json.builder.strip_prefix(STORE).and_then(|rest| {
        rest.strip_suffix("/bin/bash")
            .or_else(|| rest.strip_suffix("/bin/sh"))
    })?;
    if check_name(shell).is_err() {
        return None;
    }
    let (wrapper, script) = match json.args.as_slice() {
        [flag, script] if flag == "-e" => (None, script.strip_prefix(STORE)?),
        [flag, wrapper, script] if flag == "-e" => {
            let wrapper = wrapper.strip_prefix(STORE)?;
            if !wrapper.ends_with("-source-stdenv.sh") || check_name(wrapper).is_err() {
                return None;
            }
            (Some(wrapper), script.strip_prefix(STORE)?)
        }
        _ => return None,
    };
    (script.ends_with(suffix)
        && check_name(script).is_ok()
        && inputs.contains(&Input::Source(script.to_owned()))
        && wrapper.is_none_or(|name| inputs.contains(&Input::Source(name.to_owned()))))
    .then_some(script)
}

/// stdenv attributes that change what a dependency fetcher's `buildPhase` reads
/// or what is left in `$out` after it.
const STDENV_HOOKS: [&str; 25] = [
    "srcs",
    "sourceRoot",
    "patches",
    "preUnpack",
    "unpackPhase",
    "postUnpack",
    "unpackCmd",
    "prePatch",
    "patchPhase",
    "postPatch",
    "preBuild",
    "postBuild",
    "preConfigure",
    "configurePhase",
    "postConfigure",
    "preInstall",
    "installPhase",
    "postInstall",
    "preFixup",
    "fixupPhase",
    "postFixup",
    "prePhases",
    "postPhases",
    "phases",
    "passAsFile",
];

/// The store path in the `src` of a fetcher that reads a source directory.
/// `src = "${self}/"` is that directory too: stdenv's `unpackPhase` copies it
/// under the same name. The caller must refuse a `src` that is no directory.
fn source_directory(src: &str) -> &str {
    src.trim_end_matches('/')
}

/// The declared input whose store path is `src`: a source, or an output of an
/// input derivation.
fn source_input(
    src: &str,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<SourceInput> {
    let name = src
        .strip_prefix(STORE)
        .filter(|name| check_name(name).is_ok())?;
    let source = Input::Source(name.to_owned());
    let input = if inputs.contains(&source) {
        source
    } else {
        inputs
            .iter()
            .find(|input| {
                matches!(input, Input::Output { .. })
                    && input_outputs.get(*input).map(String::as_str) == Some(name)
            })
            .cloned()?
    };
    Some(SourceInput {
        input,
        name: name.to_owned(),
    })
}

/// The path below `src` of a stdenv `sourceRoot`, which starts with the name that
/// `src` is unpacked to: that of the store path without its hash.
fn source_root<'a>(root: &'a str, src: &SourceInput) -> Option<&'a str> {
    if root.is_empty() {
        return Some("");
    }
    let (_, name) = src.name.split_once('-')?;
    let rest = root.strip_prefix(name)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// Recognize a fetcher that downloads the packages a lockfile pins.
fn dependencies(
    json: &Json,
    structured: Option<&Map<String, Value>>,
    method: Method,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
) -> Option<Result<Recipe, String>> {
    [
        cargo_vendor::recipe,
        yarn_classic::recipe,
        go_modules::recipe,
        mix_deps::recipe,
        swiftpm_deps::recipe,
    ]
    .into_iter()
    .find_map(|recipe| recipe(json, structured, method, inputs, input_outputs))
}

/// Recognize nixpkgs' `fetchurl` before it used structured attributes, from
/// its environment. Its `builder.sh` reads the same settings as the
/// structured one, as strings: `urls` is split on blanks and a flag is `1`
/// or empty. `mirrorsListFile` and `mirrorsFile` are forwarded for `recipe()`
/// to resolve when present, while non-mirror HTTPS URLs remain usable when
/// neither mirrors attribute is set.
fn unstructured_fetchurl(
    json: &Json,
    method: Method,
    hash: Hash,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
    inline_mirrors: &InlineMirrors,
) -> Option<Result<Recipe, String>> {
    stdenv_script(json, "-builder.sh", inputs)?;
    let env = &json.env;
    // The builder reads urls. Without it, this is some other script.
    let urls = env.get("urls")?;
    Some((|| {
        if env.get("passAsFile").is_some_and(|names| !names.is_empty()) {
            return Err("passAsFile is unsupported".into());
        }
        let mut attrs = Map::new();
        let urls: Vec<Value> = urls.split_ascii_whitespace().map(Value::from).collect();
        attrs.insert("urls".into(), Value::Array(urls));
        for key in ["executable", "downloadToTemp", "showURLs"] {
            let value = match env.get(key).map(String::as_str) {
                None | Some("") => false,
                Some("1") => true,
                Some(_) => return Err(format!("{key} is not a boolean")),
            };
            attrs.insert(key.into(), Value::Bool(value));
        }
        if let Some(raw) = env.get("stripRoot") {
            let value = match raw.as_str() {
                "" => false,
                "1" => true,
                _ => return Err("stripRoot is not a boolean".into()),
            };
            attrs.insert("stripRoot".into(), Value::Bool(value));
        }
        // An empty list is an empty string. Any other value has options.
        let list = env.get("curlOptsList").map_or("", String::as_str);
        if !list.is_empty() {
            return Err("curl options are unsupported".into());
        }
        for key in [
            "curlOpts",
            "nativeBuildInputs",
            "netrcPhase",
            "postFetch",
            "outputHash",
            "outputHashMode",
            "mirrorsListFile",
            "mirrorsFile",
        ] {
            if let Some(value) = env.get(key) {
                attrs.insert(key.into(), Value::from(value.as_str()));
            }
        }
        recipe(&attrs, method, hash, inputs, input_outputs, inline_mirrors)
    })())
}

/// The reviewed `fetch_builder.sh` scripts that download `<mirror>/<filename><urlQuery>`
/// from a line-per-mirror `mirrorFile`, by their store base names, which fix
/// their contents:
/// - silversquirl/zig-flake `fetch_builder.sh`
/// - Cloudef/zig2nix `src/zig/fetch_builder.sh`, since 2b6074b9 and before it
const ZIG_MIRROR_FETCH_SCRIPTS: &[&str] = &[
    "b1j0yslwwprn0lcgln9ccf4xmbw97g4g-fetch_builder.sh",
    "09pncg31a52zh34vb6kl13yjpbf5n1f9-fetch_builder.sh",
    "2a03kh6gz1fxa1hhnk9ipn0pag6iv94c-fetch_builder.sh",
];

/// The reviewed `src/zls/fetch_builder.sh` of Cloudef/zig2nix, by its store
/// base name, which fixes its contents. It downloads directly from
/// `https://builds.zigtools.org/<filename><urlQuery>` without a `mirrorFile`.
const ZLS_FETCH_SCRIPTS: &[&str] = &["0x5m23rzagc9px28ks917lyzpxilam4y-fetch_builder.sh"];

/// Recognize zig-flake and zig2nix Zig/ZLS downloads. Their scripts try
/// `<mirror>/<filename><urlQuery>` for each line of a mirrors list (or
/// `https://builds.zigtools.org/<filename><urlQuery>` for ZLS), after
/// checking a minisign signature that the pinned hash makes redundant.
/// zig-flake also downloads a newer list from `mirrorUrl`; natively, only the
/// bound `mirrorFile` is read, so no request depends on a live list.
fn zig_mirrors(
    json: &Json,
    method: Method,
    hash: Hash,
    inputs: &BTreeSet<Input>,
    input_outputs: &BTreeMap<Input, String>,
    inline_mirrors: &InlineMirrors,
) -> Option<Result<Recipe, String>> {
    let script = stdenv_script(json, "-fetch_builder.sh", inputs)?;
    let is_zls = if ZIG_MIRROR_FETCH_SCRIPTS.contains(&script) {
        false
    } else if ZLS_FETCH_SCRIPTS.contains(&script) {
        true
    } else {
        return None;
    };
    let env = &json.env;
    Some((|| {
        if method != Method::Flat || !matches!(hash, Hash::Sha256(_)) {
            return Err("zig-flake download without a flat SHA-256".to_owned());
        }
        if env.get("outputHashMode").map(String::as_str) != Some("flat") {
            return Err("outputHashMode disagrees with the output".into());
        }
        let filename = env.get("filename").map_or("", String::as_str);
        if filename != json.name || !plain_word(filename) || filename.contains('/') {
            return Err("zig-flake filename must be the plain derivation name".into());
        }
        // The query is appended verbatim, so it must keep the URL plain.
        let query = env.get("urlQuery").map_or("", String::as_str);
        let plain_query = query.strip_prefix('?').is_some_and(|rest| {
            rest.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b",._+:@%/-=&".contains(&b))
        });
        if !(query.is_empty() || plain_query) {
            return Err("unsupported zig-flake urlQuery".into());
        }
        if is_zls {
            return Ok(Recipe {
                urls: vec![format!("https://builds.zigtools.org/{filename}{query}")],
                mirrors: None,
                kind: Kind::File { executable: false },
                fallback: false,
            });
        }
        let list_path = env
            .get("mirrorFile")
            .map(String::as_str)
            .ok_or("zig-flake needs mirrorFile among the inputs")?;
        let mirrors = resolve_mirror_list(
            list_path,
            ListFormat::Lines,
            inputs,
            input_outputs,
            inline_mirrors,
        )
        .ok_or("zig-flake needs mirrorFile among the inputs")?;
        Ok(Recipe {
            urls: vec![format!("mirror://{LINES_SITE}/{filename}{query}")],
            mirrors: Some(mirrors),
            kind: Kind::File { executable: false },
            fallback: false,
        })
    })())
}

/// Recognize a pure inline `/bin/sh -c` fixed-output derivation with no inputs
/// that writes literal file contents directly to `$out` (for example,
/// `echo cli128 > $out`, `: > $out`, or `touch $out`).
///
/// The bytes are synthesized natively without running a shell and verified
/// against the derivation's pinned hash before becoming a store object.
fn inline_shell_file(
    json: &Json,
    method: Method,
    inputs: &BTreeSet<Input>,
) -> Option<Result<Recipe, String>> {
    if !inputs.is_empty() || json.builder != "/bin/sh" {
        return None;
    }
    let [flag, script] = json.args.as_slice() else {
        return None;
    };
    if flag != "-c" {
        return None;
    }
    let bytes = parse_inline_shell_file(script)?;
    Some((|| {
        if json
            .env
            .get("passAsFile")
            .is_some_and(|names| !names.is_empty())
        {
            return Err("passAsFile is unsupported".into());
        }
        let declared = match json.env.get("outputHashMode").map(String::as_str) {
            None | Some("") => method,
            Some("flat") => Method::Flat,
            Some("recursive" | "nar") => Method::Nar,
            Some(other) => return Err(format!("outputHashMode {other} is unsupported")),
        };
        if declared != method {
            return Err("outputHashMode disagrees with the output".into());
        }
        Ok(Recipe {
            urls: Vec::new(),
            mirrors: None,
            kind: Kind::Inline(bytes),
            fallback: false,
        })
    })())
}

fn is_out_var(token: &str) -> bool {
    matches!(token, "$out" | "\"$out\"" | "${out}" | "\"${out}\"")
}

/// Words whose `echo` output is identical across POSIX shells (no flags,
/// escapes, quotes, globs or expansions).
fn plain_echo_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-:@%,/".contains(&b))
}

fn parse_inline_shell_file(script: &str) -> Option<Vec<u8>> {
    let script = script.trim();
    if script.is_empty() || script.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return None;
    }
    let tokens: Vec<&str> = script.split_ascii_whitespace().collect();
    if let ["touch", target] = tokens.as_slice()
        && is_out_var(target)
    {
        return Some(Vec::new());
    }
    let (left, right) = script.split_once('>')?;
    if right.contains('>') || !is_out_var(right.trim()) {
        return None;
    }
    // In POSIX sh, a digit-only token immediately before `>` with no
    // intervening whitespace is an IO_NUMBER file-descriptor redirection
    // (e.g. `1>$out` or `2>$out`), not an operand.
    if !left.is_empty() && !left.ends_with(|c: char| c.is_ascii_whitespace()) {
        let trailing = left
            .rsplit_once(|c: char| c.is_ascii_whitespace())
            .map_or(left, |(_, w)| w);
        if trailing.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let left = left.trim();
    if left.is_empty() || matches!(left, ":" | "true") {
        return Some(Vec::new());
    }
    let mut words = left.split_ascii_whitespace();
    if words.next() != Some("echo") {
        return None;
    }
    let args: Vec<&str> = words.collect();
    if args.first().is_some_and(|w| w.starts_with('-')) {
        return None;
    }
    if !args.iter().all(|w| plain_echo_word(w)) {
        return None;
    }
    let mut bytes = args.join(" ").into_bytes();
    bytes.push(b'\n');
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn clearing_keeps_the_reservation_and_what_links_lead_to() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let (outside, reserved) = (dir.path().join("outside"), dir.path().join("reserved"));
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "").unwrap();
        reserve(&reserved).unwrap();
        let before = fs::metadata(&reserved).unwrap();
        let tree = reserved.join("tree");
        fs::create_dir(&tree).unwrap();
        for link in [reserved.join("link"), tree.join("link")] {
            symlink(&outside, link).unwrap();
        }
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();
        let state = jdix_store::state_directory(&reserved).unwrap();
        fs::create_dir(&state).unwrap();
        fs::write(state.join("claim"), "").unwrap();

        clear(&reserved).unwrap();
        let after = fs::metadata(&reserved).unwrap();
        assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
        assert_eq!(after.mode(), before.mode());
        assert_eq!(fs::read_dir(&reserved).unwrap().count(), 0);
        assert!(!state.exists());
        assert!(outside.join("kept").exists());
        assert!(matches!(reserve(&reserved), Err(BuildError::Occupied(_))));
        // Without any state, it is the same.
        clear(&reserved).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_mirrors_list_is_not_read_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (outside, list) = (dir.path().join("outside"), dir.path().join("list"));
        fs::write(&outside, "https://example.org\n").unwrap();
        assert_eq!(read_list(&outside).unwrap(), b"https://example.org\n");
        std::os::unix::fs::symlink(&outside, &list).unwrap();
        assert!(read_list(&list).is_err());
        assert!(read_list(dir.path()).is_err());
    }

    /// The parsed mirrors list of the site `x`, and what it was parsed as.
    fn mirrors(bases: &[&str]) -> (BTreeMap<String, Vec<String>>, MirrorList) {
        let list = MirrorList {
            source: MirrorSource::Inline(Vec::new()),
            name: "mirrors-list".into(),
            format: ListFormat::Nixpkgs,
        };
        let text = format!("declare -a _mirror_x=({})\n", bases.join(" "));
        let mirrors = parse_mirrors(text.as_bytes(), &list).unwrap();
        (mirrors, list)
    }

    /// The URLs of `files` from the mirrors `bases`, as many as `take`.
    fn mirror_urls(files: &[&str], bases: &[&str], take: usize) -> Result<Vec<String>, BuildError> {
        let (mirrors, list) = mirrors(bases);
        let recipe = Recipe {
            urls: files.iter().map(|f| format!("mirror://x/{f}")).collect(),
            mirrors: Some(list),
            kind: Kind::File { executable: false },
            fallback: false,
        };
        Ok(recipe.urls("x.drv", &mirrors)?.take(take).collect())
    }

    #[test]
    fn mirrors_give_the_same_urls_as_before_they_were_sorted_out() {
        let bases = [
            "http://a/",
            "https://",
            "https:",
            "https://a",
            "https://a:",
            "https://a/",
            "h",
            "https://u@a/",
            "https://a:x/",
            "ftp://a",
            "https://a.b:1/c",
        ];
        let files = [
            "f", "f/g", ".b/f", "//b/f", "80/f", "f g", "f\n", "?", "@a/f",
        ];
        let expected: Vec<String> = files
            .iter()
            .flat_map(|file| bases.iter().map(move |base| format!("{base}{file}")))
            .filter(|url| downloadable(url))
            .collect();
        assert!(expected.contains(&"https://a.b/f".to_owned()));
        assert_eq!(mirror_urls(&files, &bases, usize::MAX).unwrap(), expected);
    }

    #[test]
    fn mirrors_that_cannot_be_used_are_not_tried_for_each_url() {
        let files = vec!["f"; 2_000];
        let list = |base| vec![base; 2_000];
        let mut unusable = list("http://a/");
        assert_eq!(mirror_urls(&files, &unusable, 1).unwrap().len(), 0);
        unusable.push("https://a/");
        assert_eq!(mirror_urls(&files, &unusable, 1).unwrap(), ["https://a/f"]);
        assert_eq!(
            mirror_urls(&files, &list("https://a/"), 1).unwrap().len(),
            1
        );
        assert!(matches!(
            mirror_urls(&files, &list("https://a:"), 1),
            Err(Unsupported(reason)) if reason.contains("too many mirror:// URLs")
        ));
        // Planning asks each time for the first URL, so they are left out before.
        let (kept, _) = mirrors(&["http://a/", "h", "https://a/", "https://:/"]);
        assert_eq!(kept["x"], ["h", "https://a/"]);
    }

    #[test]
    fn fetchzip_script_matches_the_pinned_nixpkgs() {
        // postFetch of fetchFromGitHub at nixpkgs dd3cfcafd3168dacca0c76edcb40f60247041ade.
        let tails = FETCHZIP_OLD_TAILS.iter().map(|tail| (*tail, true));
        for (tail, skip_hidden) in [(FETCHZIP_TAIL, false)].into_iter().chain(tails) {
            for (name, zip) in [("download.tar.gz", false), ("v1.zip", true)] {
                assert_eq!(
                    parse_fetchzip(&format!("{FETCHZIP_HEAD}{name}{tail}")),
                    Some(Fetchzip { zip, skip_hidden })
                );
            }
            for script in [
                format!("{FETCHZIP_HEAD}{tail}"),
                format!("{FETCHZIP_HEAD}x\"; curl evil; \"{tail}"),
                format!("{FETCHZIP_HEAD}download.tar.gz{tail}rm -r $out\n"),
            ] {
                assert_eq!(parse_fetchzip(&script), None);
            }
        }
    }

    #[test]
    fn inline_shell_file_parses_only_pure_literal_writes() {
        assert_eq!(
            parse_inline_shell_file("echo cli128 > $out"),
            Some(b"cli128\n".to_vec())
        );
        assert_eq!(
            parse_inline_shell_file("echo cli128>$out"),
            Some(b"cli128\n".to_vec())
        );
        assert_eq!(
            parse_inline_shell_file("echo 1 > $out"),
            Some(b"1\n".to_vec())
        );
        assert_eq!(
            parse_inline_shell_file("echo hello world > \"${out}\"\n"),
            Some(b"hello world\n".to_vec())
        );
        assert_eq!(parse_inline_shell_file("echo > $out"), Some(b"\n".to_vec()));
        assert_eq!(parse_inline_shell_file(": > $out"), Some(Vec::new()));
        assert_eq!(parse_inline_shell_file("> \"$out\""), Some(Vec::new()));
        assert_eq!(parse_inline_shell_file("true > ${out}"), Some(Vec::new()));
        assert_eq!(parse_inline_shell_file("touch $out"), Some(Vec::new()));

        // Reject shell flags, escapes, expansions, descriptor redirections,
        // pipelines and other targets.
        for rejected in [
            "",
            "echo -n cli128 > $out",
            "echo 'a\\nb' > $out",
            "echo $HOME > $out",
            "echo 1>$out",
            "echo foo 2>$out",
            "echo foo 2> $out",
            "echo cli128 >> $out",
            "echo cli128 > $out; touch /tmp/pwn",
            "echo cli128 > $out\necho extra > $out",
            "curl https://example.invalid > $out",
            "echo cli128 > /tmp/out",
        ] {
            assert_eq!(
                parse_inline_shell_file(rejected),
                None,
                "unexpectedly accepted {rejected:?}"
            );
        }
    }
}
