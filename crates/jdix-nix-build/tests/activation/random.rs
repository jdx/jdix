//! Random flakes that may or may not learn something of their Git metadata.
//!
//! Each one is evaluated from the same files in several Git states. If the trace of one
//! says that the metadata was not read, all others have to give the same result.
use super::*;

const FLAKES: usize = 1200;
const LOCK: &str = r#"{"version":7,"root":"root","nodes":{"root":{"inputs":{"sub":"sub","raw":"raw"}},
  "sub":{"original":{"path":"./sub","type":"path"},"locked":{"path":"./sub","type":"path"},"parent":[]},
  "raw":{"flake":false,"original":{"path":"./raw","type":"path"},"locked":{"path":"./raw","type":"path"},"parent":[]}}}"#;

const NAMES: &[&str] = &[
    "rev",
    "shortRev",
    "dirtyRev",
    "dirtyShortRev",
    "revCount",
    "lastModified",
    "lastModifiedDate",
    "submodules",
    "narHash",
    "outPath",
    "a",
    "packages",
    "inputs",
    "sourceInfo",
];

const SETS: &[&str] = &[
    "self",
    "self",
    "self.sourceInfo",
    "inputs.self",
    "sub",
    "sub.sourceInfo",
    "sub.me",
    "raw",
    "inputs",
    "self.packages",
    "self.outputs",
    "{ }",
    "{ a = 1; }",
    "{ rev = \"none\"; }",
    "{ narHash = \"x\"; }",
    "{ inherit (self) narHash; }",
    "{ inherit (self) outPath; }",
];

/// `S` stands for a set and `N` for a name, each time another one.
const SET_OPERATIONS: &[&str] = &[
    "(S // S)",
    "(S // S)",
    "(S // S)",
    "(removeAttrs S [ \"N\" \"N\" ])",
    "(removeAttrs S [ \"N\" \"N\" ])",
    "(removeAttrs S [ \"outPath\" \"lastModified\" \"lastModifiedDate\" \"submodules\" ])",
    "(removeAttrs S (builtins.attrNames S))",
    "(builtins.intersectAttrs S S)",
    "(builtins.intersectAttrs S S)",
    "(builtins.mapAttrs (n: v: v) S)",
    "(builtins.zipAttrsWith (n: builtins.head) [ S S ])",
    "(builtins.listToAttrs (map (name: { inherit name; value = 1; }) (builtins.attrNames S)))",
    "(({ N ? 1, ... }@args: args) S)",
    "(builtins.functionArgs ({ rev ? 1, narHash ? 2 }: 1) // S)",
    "(builtins.head (builtins.attrValues { x = S; }))",
    "(builtins.head (builtins.catAttrs \"s\" [ { s = S; } ]))",
    "(builtins.head (builtins.sort (a: b: a ? N) [ S S ]))",
    "(builtins.head (builtins.partition (x: x ? N) [ S { rev = 1; } ]).right)",
    "(builtins.head (builtins.genericClosure { startSet = [ { key = 1; s = S; } ]; operator = x: [ ]; })).s",
    "(builtins.foldl' (a: b: a // b) { } [ S S ])",
    "(builtins.tryEval S).value",
    "(builtins.seq S S)",
    "(if S ? N then S else S)",
    "(let body = S; in body)",
    "(rec { x = S; y = x; }.y)",
];

const RESULTS: &[&str] = &[
    "yes (S ? N)",
    "yes (S ? N.N)",
    "yes (builtins.hasAttr \"N\" S)",
    "yes (S == S)",
    "yes ([ S ] == [ S ])",
    "yes (builtins.elem S [ S S ])",
    "yes (builtins.unsafeGetAttrPos \"N\" S == null)",
    "yes (builtins.tryEval (S.N or (throw \"x\"))).success",
    "yes (builtins.tryEval (builtins.deepSeq S 1)).success",
    "yes (({ N ? null, ... }@args: args ? N) S)",
    "yes (builtins.catAttrs \"N\" [ S ] == [ ])",
    "yes (builtins.isString (S.N or null))",
    "yes ({ __functor = s: a: a ? N; } S)",
    "yes (builtins.any (x: x ? N) [ S ])",
    "yes (builtins.length (builtins.attrNames S) > 3)",
    "toString (builtins.length (builtins.attrValues S))",
    "builtins.concatStringsSep \",\" (builtins.attrNames S)",
    "yes ((with { rev = null; }; with S; rev) == null)",
    "builtins.toJSON S",
    "builtins.toXML S",
    "toString S",
    "yes (builtins.scopedImport ({ rev = null; } // S) ./scoped.nix == null)",
    "(builtins.derivation (S // { name = \"x\"; system = \"s\"; builder = \"b\"; })).drvPath",
];

/// Xorshift, so that each run has the same flakes.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % limit
    }

    fn pick(&mut self, from: &[&'static str]) -> &'static str {
        from[self.below(from.len())]
    }

    fn set(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.pick(SETS).to_owned();
        }
        let operation = self.pick(SET_OPERATIONS);
        self.fill(operation, depth - 1)
    }

    fn fill(&mut self, template: &str, depth: usize) -> String {
        let mut text = String::new();
        let mut last = ' ';
        let mut rest = template.chars().peekable();
        while let Some(c) = rest.next() {
            let alone =
                !last.is_alphanumeric() && !rest.peek().is_some_and(|c| c.is_alphanumeric());
            match c {
                'S' if alone => text.push_str(&self.set(depth)),
                'N' if alone => text.push_str(self.pick(NAMES)),
                _ => text.push(c),
            }
            last = c;
        }
        text
    }
}

/// The derivation in each Git state and whether the metadata counts as read, if it evaluates.
fn evaluate(expr: &str) -> Vec<Option<(bool, String)>> {
    let mut project = Project::new();
    project.write("flake.lock", LOCK);
    project.write("scoped.nix", "rev");
    project.write("raw/file", "raw");
    project.write("sub/flake.nix", "{ outputs = { self }: { me = self; }; }");
    project.write(
        "flake.nix",
        &format!(
            r#"{{
  inputs.sub.url = "path:./sub";
  inputs.raw = {{ url = "path:./raw"; flake = false; }};
  outputs = {{ self, sub, raw }}@inputs: let yes = b: if b then "yes" else "no"; in {{
    packages.x86_64-linux.default = builtins.derivation {{
      name = "probe";
      system = "x86_64-linux";
      builder = "/bin/sh";
      args = [ ({expr}) ];
    }};
  }};
}}
"#
        ),
    );
    project.last_modified = Some(1_700_000_000);
    let states = git_states().into_iter().map(|git| {
        project.git = git;
        let flake = project.snapshot();
        let inputs = flake.fetch(no_network).unwrap();
        let traced = flake.resolve_installable_traced(&inputs, SYSTEM, DEFAULT, None);
        let traced = traced.ok()?;
        let metadata = traced.reads().metadata;
        Some((metadata, traced.into_resolved().closure.drv_path))
    });
    states.collect()
}

#[test]
fn no_random_flake_sees_git_metadata_without_a_record() {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let flakes: Vec<String> = (0..FLAKES)
        .map(|_| {
            let depth = random.below(4);
            let result = random.pick(RESULTS);
            random.fill(result, depth)
        })
        .collect();
    let (mut silent, mut differ) = (0, 0);
    std::thread::scope(|scope| {
        let workers: Vec<_> = flakes
            .chunks(FLAKES.div_ceil(threads))
            .map(|part| scope.spawn(|| part.iter().map(|expr| (expr, evaluate(expr))).collect()))
            .collect();
        for worker in workers {
            let found: Vec<_> = worker.join().unwrap();
            for (expr, states) in found {
                let mut drvs = states
                    .iter()
                    .map(|state| state.as_ref().map(|(_, drv)| drv));
                let first = drvs.next().unwrap();
                let same = drvs.all(|drv| drv == first);
                let unread = states.iter().flatten().any(|(metadata, _)| !metadata);
                assert!(same || !unread, "{expr}: {states:?}");
                silent += usize::from(unread);
                differ += usize::from(!same);
            }
        }
    });
    // The flakes are of both kinds, so the comparison means something.
    assert!(
        silent > FLAKES / 10 && differ > FLAKES / 10,
        "{silent} {differ}"
    );
}
