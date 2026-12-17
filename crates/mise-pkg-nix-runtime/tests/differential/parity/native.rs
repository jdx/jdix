//! The native side: the locked flake closure as shipped, and the verified
//! archive evaluator with the flake call emulated in an expression.
use crate::SYSTEM;
use mise_pkg_nix_eval::verified::{self, FlakeClosure};
use mise_pkg_nix_eval::{ArchiveProfile, CompatibilityTarget, Value};
use mise_pkg_nix_runtime::DerivationClosure;
use mise_pkg_store::source::{LargeSource, nar_from_files, nar_hash};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// The let-bound name of the selected package inside [Native::emulation].
pub const PACKAGE: &str = "package";

pub enum Kind {
    Derivation,
    List(Vec<Kind>),
    Other,
}

/// What the native evaluator reports about one derivation, shaped like the
/// fields of Nix's derivation JSON. Paths are full store paths.
pub struct Info {
    pub drv_path: String,
    pub outputs: BTreeMap<String, Option<String>>,
    pub system: String,
    pub builder: String,
    pub args: Vec<String>,
    /// Environment strings. With structured attributes, only the outputs,
    /// as in the `env` of Nix's version 4 derivation JSON.
    pub env: BTreeMap<String, String>,
    /// Structured attributes, compared with `structuredAttrs` in that JSON.
    pub json: Option<Json>,
    pub input_drvs: BTreeSet<String>,
    pub input_srcs: BTreeSet<String>,
    /// For each attribute: a derivation, a list (with item kinds) or other.
    pub kinds: BTreeMap<String, Kind>,
    /// Output paths of each derivation held directly in an attribute or a
    /// list item, by `.drv` path, from this same evaluation.
    /// Every map seen for a `.drv` is kept, so an inconsistent duplicate
    /// cannot hide behind a consistent one.
    pub dep_outputs: BTreeMap<String, Vec<BTreeMap<String, Option<String>>>>,
}

pub struct Native<'a> {
    source: LargeSource<'a>,
    nar_hash: String,
    flake: &'a str,
    lock: &'a str,
    /// An extra nixpkgs overlay for the substituted run, to check the walk
    /// against a deliberate divergence. Empty in normal runs.
    pub overlay: String,
}

/// Quote an attribute name for use in a generated selector.
pub fn attr(key: &str) -> String {
    let mut quoted = String::from("\"");
    for c in key.chars() {
        match c {
            '"' | '\\' | '$' => {
                quoted.push('\\');
                quoted.push(c);
            }
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn plain(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(v) => v.into(),
        Value::Int(v) => v.into(),
        Value::String(v) => v.into(),
        Value::List(v) => Json::Array(v.into_iter().map(plain).collect()),
        Value::Attrs(v) => Json::Object(v.into_iter().map(|(k, v)| (k, plain(v))).collect()),
    }
}

fn error_json(error: &mise_pkg_nix_eval::Error) -> Json {
    json!({ "message": error.to_string(), "debug": format!("{error:?}") })
}

// Nix's coercion of derivation attributes into environment strings. Paths
// are copied (interpolated), unlike explicit toString.
const INFO: &str = r#"
  let
    d = SELECTOR;
    a = d.drvAttrs;
    isDrv = v: builtins.isAttrs v && (v.type or null) == "derivation";
    # Like Nix, no separator follows an empty nested list.
    coerceList = l:
      let n = builtins.length l; in
      builtins.concatStringsSep "" (builtins.genList (i:
        let x = builtins.elemAt l i; in
        coerce x + (if i + 1 < n && !(builtins.isList x && builtins.length x == 0) then " " else "")) n);
    coerce = v:
      if builtins.isList v then coerceList v
      else if builtins.isBool v then (if v then "1" else "")
      else if builtins.isNull v then ""
      else if builtins.isPath v then "${v}"
      else toString v;
    ignoreNulls = a.__ignoreNulls or false;
    structured = a.__structuredAttrs or false;
    names = builtins.filter
      (n: n != "args" && n != "__ignoreNulls" && !(ignoreNulls && builtins.isNull a.${n})
        && !(structured && n == "__structuredAttrs"))
      (builtins.attrNames a);
    # Nix's JSON shows only the outputs in env for structured attributes.
    plainNames = if structured then [ ] else names;
    attrEnv = builtins.listToAttrs (map (n: { name = n; value = coerce a.${n}; }) plainNames);
    jsonish = v:
      if isDrv v || builtins.isPath v || (builtins.isAttrs v && (v ? __toString || v ? outPath)) then coerce v
      else if builtins.isList v then map jsonish v
      else if builtins.isAttrs v then builtins.mapAttrs (n: jsonish) v
      else v;
    json = builtins.listToAttrs (map (n: { name = n; value = jsonish a.${n}; }) names);
    flat = v:
      if builtins.isList v then builtins.concatLists (map flat v)
      else if builtins.isAttrs v then builtins.concatLists (map flat (builtins.attrValues v))
      else if builtins.isString v then [ v ]
      else [ ];
    outputs = builtins.listToAttrs (map (o: { name = o.outputName; value = o.outPath; }) d.all);
    args = map coerce (a.args or [ ]);
    everything = builtins.concatStringsSep " "
      ([ (coerce a.builder) ] ++ args ++ (if structured then flat json else builtins.attrValues attrEnv));
    context = builtins.getContext everything;
    kind = v:
      if isDrv v then "drv"
      else if builtins.isList v then map (x: if isDrv x then "drv" else "other") v
      else "other";
    deps = builtins.concatMap
      (v: builtins.filter isDrv (if builtins.isList v then v else [ v ]))
      (builtins.attrValues a);
    depOutputs = map (x: {
      drv = x.drvPath;
      outputs = builtins.listToAttrs (map (o: { name = o.outputName; value = o.outPath; }) (x.all or [ ]));
    }) deps;
  in {
    drvPath = d.drvPath;
    inherit outputs args;
    system = coerce a.system;
    builder = coerce a.builder;
    env = attrEnv // outputs;
    json = if structured then json else null;
    inputs = map (n: {
      path = n;
      drv = context.${n} ? outputs || context.${n} ? allOutputs;
    }) (builtins.attrNames context);
    kinds = builtins.mapAttrs (n: kind) a;
    inherit depOutputs;
  }
"#;

fn text(value: &Json, key: &str) -> Result<String, Json> {
    value[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| json!({ "message": format!("probe result lacks {key}") }))
}

fn kind(value: &Json) -> Kind {
    match value {
        Json::String(s) if s == "drv" => Kind::Derivation,
        Json::Array(items) => Kind::List(items.iter().map(kind).collect()),
        _ => Kind::Other,
    }
}

fn info(value: Json) -> Result<Info, Json> {
    let strings = |key: &str| -> BTreeMap<String, String> {
        value[key]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect()
    };
    let mut input_drvs = BTreeSet::new();
    let mut input_srcs = BTreeSet::new();
    for input in value["inputs"].as_array().into_iter().flatten() {
        let path = text(input, "path")?;
        if input["drv"] == true {
            input_drvs.insert(path);
        } else {
            input_srcs.insert(path);
        }
    }
    Ok(Info {
        drv_path: text(&value, "drvPath")?,
        outputs: strings("outputs")
            .into_iter()
            .map(|(k, v)| (k, Some(v)))
            .collect(),
        system: text(&value, "system")?,
        builder: text(&value, "builder")?,
        args: value["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        env: strings("env"),
        json: (!value["json"].is_null()).then(|| value["json"].clone()),
        input_drvs,
        input_srcs,
        dep_outputs: value["depOutputs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|dep| {
                let outputs = dep["outputs"].as_object()?;
                let outputs = outputs
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().map(str::to_owned)))
                    .collect();
                Some((dep["drv"].as_str()?.to_owned(), outputs))
            })
            .fold(BTreeMap::<_, Vec<_>>::new(), |mut all, (drv, outputs)| {
                all.entry(drv).or_default().push(outputs);
                all
            }),
        kinds: value["kinds"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), kind(v)))
            .collect(),
    })
}

impl<'a> Native<'a> {
    pub fn new(nar: &'a [u8], nar_hash: &str, flake: &'a str, lock: &'a str) -> io::Result<Self> {
        Ok(Self {
            source: LargeSource::verify(nar, nar_hash)?,
            nar_hash: nar_hash.to_owned(),
            flake,
            lock,
            overlay: String::new(),
        })
    }

    fn evaluate(&self, expression: &str) -> Result<Json, Json> {
        CompatibilityTarget::Nix2_36
            .evaluate_archive_with_profile(expression, &self.source, ArchiveProfile::Nixpkgs)
            .map(plain)
            .map_err(|e| error_json(&e))
    }

    /// Call the root flake's outputs the way Nix's call-flake.nix does, with
    /// the nixpkgs flake built from its own flake.nix and source metadata
    /// matching the official side's path input (outPath and narHash). With
    /// `substitute`, `legacyPackages` is the same expression as in nixpkgs'
    /// flake.nix but with `impure-overlays.nix` replaced by `[ ]`, its value
    /// under pure evaluation.
    fn emulation(&self, substitute: bool, package: &str, body: &str) -> String {
        let outputs = if substitute {
            "substituted"
        } else {
            "nixpkgsOutputs"
        };
        format!(
            r#"
let
  system = "{SYSTEM}";
  sourceInfo = {{ outPath = "${{./.}}"; narHash = "{hash}"; }};
  nixpkgsOutputs = (import ./flake.nix).outputs {{ self = nixpkgs; }};
  substituted = nixpkgsOutputs // {{
    legacyPackages = {{
      ${{system}} = import ./. {{
        inherit system;
        overlays = [
          (final: prev: {{ lib = prev.lib.extend (import ./lib/flake-version-info.nix nixpkgs); }})
          {overlay}
        ];
      }};
    }};
  }};
  outputs = {outputs};
  nixpkgs = outputs // sourceInfo // {{ _type = "flake"; inputs = {{ }}; inherit outputs sourceInfo; }};
  rootOutputs = ({flake}).outputs {{ self = root; inherit nixpkgs; }};
  root = rootOutputs // {{ _type = "flake"; inputs = {{ inherit nixpkgs; }}; outputs = rootOutputs; }};
  {PACKAGE} = rootOutputs.packages.${{system}}.{package};
in
{body}
"#,
            hash = self.nar_hash,
            overlay = self.overlay,
            flake = self.flake,
            package = attr(package),
        )
    }

    pub fn package(&self, package: &str, substitute: bool) -> Result<Info, Json> {
        self.package_info(package, substitute, PACKAGE)
    }

    pub fn package_info(
        &self,
        package: &str,
        substitute: bool,
        selector: &str,
    ) -> Result<Info, Json> {
        let body = INFO.replace("SELECTOR", selector);
        info(self.evaluate(&self.emulation(substitute, package, &body))?)
    }

    /// The production API exactly as a caller would use it: the unchanged,
    /// GitHub-locked fixture as the root archive and the verified nixpkgs
    /// archive as its only input.
    pub fn flake_closure(&self, package: &str) -> Result<FlakeClosure, Json> {
        let files = [
            ("flake.lock", self.lock.as_bytes(), false),
            ("flake.nix", self.flake.as_bytes(), false),
        ];
        let stage = |stage: &str, message: String| json!({ "stage": stage, "message": message });
        let nar = nar_from_files(files).map_err(|e| stage("nar_from_files", e.to_string()))?;
        let root = LargeSource::verify(&nar, &nar_hash(&nar))
            .map_err(|e| stage("LargeSource::verify(root)", e.to_string()))?;
        let inputs = BTreeMap::from([("nixpkgs".to_owned(), &self.source)]);
        verified::flake_closure(self.lock, &root, &inputs, SYSTEM, package).map_err(|e| {
            let mut error = error_json(&e);
            error["stage"] = "verified::flake_closure".into();
            error
        })
    }

    /// Smaller expressions that localize failures in the package runs.
    /// Each records the native result. The comment states what official
    /// Nix returns under pure evaluation.
    pub fn probes(&self) -> Vec<Json> {
        let pure = r#"{ system = "x86_64-linux"; config = { }; overlays = [ ]; }"#;
        let cases = [
            (
                "nixpkgs-import",
                format!("(import ./. {pure}).hello.drvPath"),
                None,
                "a hello .drv path",
            ),
            (
                "nixpkgs-flake-lib",
                "((import ./flake.nix).outputs { self = { }; }).lib.trivial.release".into(),
                Some("flake.nix"),
                "\"26.11\"",
            ),
            (
                "impure-overlays",
                "import ./pkgs/top-level/impure-overlays.nix".into(),
                Some("pkgs/top-level/impure-overlays.nix"),
                "[ ] (no overlays under pure evaluation)",
            ),
            (
                "path-exists-outside",
                r#"builtins.pathExists "/.config/nixpkgs/overlays.nix""#.into(),
                None,
                "false (impure-overlays.nix probes $HOME paths with HOME unset)",
            ),
            (
                "import-flake-input",
                format!(r#"(import {{ outPath = "${{./.}}"; }} {pure}).hello.name"#),
                None,
                "\"hello-2.12.3\" (import coerces the input set via outPath)",
            ),
            (
                "flake-legacy-packages",
                self.emulation(
                    false,
                    "default",
                    "nixpkgs.legacyPackages.${system}.hello.name",
                ),
                None,
                "\"hello-2.12.3\"",
            ),
        ];
        cases
            .into_iter()
            .map(|(name, expression, file, nix)| {
                let native = match self.evaluate(&expression) {
                    Ok(value) => json!({ "ok": value }),
                    Err(error) => json!({ "error": error }),
                };
                let mut probe = json!({ "probe": name, "nix": nix, "native": native });
                if let Some(file) = file {
                    probe["file"] = file.into();
                    probe["unsupported"] = self.scan(file);
                }
                probe
            })
            .collect()
    }

    /// Archive errors carry no source position. For a probe that names a
    /// file, list the constructs in it the evaluator rejects on their own:
    /// lookup paths (`<name>`) and each `builtins.NAME` that is unsupported.
    fn scan(&self, file: &str) -> Json {
        let Ok(bytes) = self.source.file(file) else {
            return json!({ "error": "file not in archive" });
        };
        let Ok(text) = std::str::from_utf8(bytes) else {
            return json!({ "error": "not UTF-8" });
        };
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        for (number, line) in text.lines().enumerate() {
            let code = line.split('#').next().unwrap_or_default();
            for (column, _) in code.match_indices('<') {
                let rest = &code[column + 1..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || "._/+-".contains(c)))
                    .unwrap_or(rest.len());
                if end > 0 && rest[end..].starts_with('>') {
                    found.push(json!({
                        "construct": format!("<{}>", &rest[..end]),
                        "position": format!("{file}:{}:{}", number + 1, column + 1),
                        "native": "lookup paths are unsupported",
                    }));
                }
            }
            for (column, _) in code.match_indices("builtins.") {
                let rest = &code[column + "builtins.".len()..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '\''))
                    .unwrap_or(rest.len());
                let name = &rest[..end];
                if name.is_empty() || !seen.insert(name.to_owned()) {
                    continue;
                }
                if let Err(error) = self.evaluate(&format!("builtins.typeOf builtins.{name}")) {
                    found.push(json!({
                        "construct": format!("builtins.{name}"),
                        "position": format!("{file}:{}:{}", number + 1, column + 1),
                        "native": error["message"],
                    }));
                }
            }
        }
        Json::Array(found)
    }
}

/// Compare the complete closure: the same `.drv` paths, and for each one
/// the same version 4 JSON, field for field.
pub fn closure_verdict(result: Result<FlakeClosure, Json>, nix: &DerivationClosure) -> Json {
    let native = match result {
        Err(error) => return json!({ "status": "native-rejected", "error": error }),
        Ok(native) => native,
    };
    let official: BTreeSet<&String> = nix.derivations.keys().collect();
    let ours: BTreeSet<&String> = native.derivations.keys().collect();
    let mut differing = Vec::new();
    for path in official.intersection(&ours) {
        let (a, b) = (&nix.derivations[*path], &native.derivations[*path].json);
        if a == b {
            continue;
        }
        let empty = serde_json::Map::new();
        let (a, b) = (a.as_object().unwrap_or(&empty), b.as_object().unwrap_or(&empty));
        let mut fields = Vec::new();
        for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
            let (x, y) = (a.get(key), b.get(key));
            if x == y {
                continue;
            }
            match (x, y) {
                (Some(Json::Object(x)), Some(Json::Object(y))) => {
                    for inner in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
                        if x.get(inner) != y.get(inner) {
                            fields.push(json!({
                                "field": format!("{key}.{inner}"),
                                "nix": x.get(inner), "native": y.get(inner),
                            }));
                        }
                    }
                }
                _ => fields.push(json!({ "field": key, "nix": x, "native": y })),
            }
        }
        differing.push(json!({ "drv": path, "fields": fields }));
    }
    let missing: Vec<&&String> = official.difference(&ours).collect();
    let extra: Vec<&&String> = ours.difference(&official).collect();
    let status = if missing.is_empty()
        && extra.is_empty()
        && differing.is_empty()
        && native.drv_path == nix.root.drv_path
    {
        "match"
    } else {
        "mismatch"
    };
    json!({
        "status": status,
        "attribute": native.attribute,
        "drv_path": native.drv_path,
        "derivations": native.derivations.len(),
        "sources": native.sources.len(),
        "missing_from_native": missing,
        "extra_in_native": extra,
        "differing": differing,
    })
}
