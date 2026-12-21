//! Canonical UTF-8 ATerm for input-addressed and fixed-output derivations.
//! See <https://nix.dev/manual/nix/2.36/protocols/derivation-aterm>.
//! Callers supply already lowered fields and trusted dependency identities.
//! No evaluation, store access, or builder execution occurs here.

mod fixed;

use crate::{identity, metadata::path_hash};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Error, ErrorKind, Result};

/// A dependency and the outputs selected from it.
pub struct Input<'a> {
    /// The dependency's [Computed::input_hash] or
    /// [identity::FixedOutput::input_hash] for a fixed `out` dependency.
    pub input_hash: [u8; 32],
    pub outputs: BTreeSet<&'a str>,
}

/// Stable, non-dynamic Derive fields with no deferred outputs.
pub struct Derivation<'a> {
    pub name: &'a str,
    pub outputs: BTreeSet<&'a str>,
    /// Keyed by full logical store paths ending in .drv.
    pub inputs: BTreeMap<&'a str, Input<'a>>,
    pub sources: BTreeSet<&'a str>,
    pub system: &'a str,
    pub builder: &'a str,
    pub args: Vec<&'a str>,
    /// Exact environment excluding output variables, which the serializer inserts.
    /// Include name, system, builder, outputs, or verbatim __json as applicable.
    pub env: BTreeMap<&'a str, &'a str>,
}

#[derive(Debug)]
pub struct Computed {
    /// Canonical file contents, without a trailing newline.
    pub aterm: String,
    pub drv_path: String,
    pub outputs: BTreeMap<String, String>,
    /// SHA-256 used to derive this node's output paths.
    pub masked_hash: [u8; 32],
    /// SHA-256 to substitute for this node's .drv path in a parent.
    pub input_hash: [u8; 32],
}

/// Digest of a fixed output with no references.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixedHash {
    /// SHA-256 of the file bytes.
    Flat([u8; 32]),
    /// SHA-256 of the uncompressed NAR.
    Nar([u8; 32]),
    /// SHA-512 of the file bytes.
    FlatSha512([u8; 64]),
    /// SHA-512 of the uncompressed NAR.
    NarSha512([u8; 64]),
    /// SHA-1 of the file bytes.
    FlatSha1([u8; 20]),
    /// SHA-1 of the uncompressed NAR.
    NarSha1([u8; 20]),
    /// MD5 of the file bytes.
    FlatMd5([u8; 16]),
    /// MD5 of the uncompressed NAR.
    NarMd5([u8; 16]),
}

#[derive(Debug)]
pub struct ComputedFixed {
    pub aterm: String,
    pub drv_path: String,
    /// Only this identity is used when hashing a dependent derivation.
    pub output: identity::FixedOutput,
}

fn invalid(reason: &'static str) -> Error {
    Error::new(ErrorKind::InvalidInput, reason)
}

fn quote(s: &mut String, value: &str) {
    s.reserve(value.len() + 2);
    s.push('"');
    let mut start = 0;
    for (index, byte) in value.bytes().enumerate() {
        let escape = match byte {
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            b'"' => "\\\"",
            b'\\' => "\\\\",
            _ => continue,
        };
        // Only ASCII bytes need escaping, so each split is a UTF-8 boundary.
        s.push_str(&value[start..index]);
        s.push_str(escape);
        start = index + 1;
    }
    s.push_str(&value[start..]);
    s.push('"');
}

// Encode into the enclosing buffer. Large closures have many small lists,
// often with just one output name per input.
fn list<T>(
    s: &mut String,
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(&mut String, T),
) {
    s.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i != 0 {
            s.push(',');
        }
        write(s, item);
    }
    s.push(']');
}

fn tuple<const N: usize>(s: &mut String, values: [&str; N]) {
    s.push('(');
    for (i, value) in values.into_iter().enumerate() {
        if i != 0 {
            s.push(',');
        }
        quote(s, value);
    }
    s.push(')');
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 211
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

fn edge(s: &mut String, key: &str, outputs: &BTreeSet<&str>) {
    s.push('(');
    quote(s, key);
    s.push(',');
    list(s, outputs.iter().copied(), quote);
    s.push(')');
}

// These pieces are invariant across the masked hash, dependency hash and
// on-disk ATerm. The environment omits just the path values of output
// variables. Each insertion offset follows the comma after a quoted key.
struct Encoder<'a> {
    fields: String,
    env: String,
    outputs: Vec<(&'a str, usize)>,
}

impl Encoder<'_> {
    fn resolve(
        &self,
        paths: &BTreeMap<String, String>,
        method: &str,
        digest: &str,
    ) -> impl Fn(&str) -> String + '_ {
        let mut outputs = String::new();
        let mut vars = String::with_capacity(
            self.env.len()
                + paths.values().map(String::len).sum::<usize>()
                + 2 * self.outputs.len(),
        );
        let mut start = 0;
        // The environment and output declarations use the same name order.
        list(&mut outputs, &self.outputs, |s, &(name, offset)| {
            let path = paths.get(name).map_or("", String::as_str);
            tuple(s, [name, path, method, digest]);
            vars.push_str(&self.env[start..offset]);
            quote(&mut vars, path);
            start = offset;
        });
        vars.push_str(&self.env[start..]);
        move |inputs| {
            [
                "Derive(",
                &outputs,
                ",",
                inputs,
                ",",
                &self.fields,
                ",",
                &vars,
                ")",
            ]
            .concat()
        }
    }
}

impl Derivation<'_> {
    fn validate(&self) -> Result<()> {
        if self.outputs.is_empty()
            || self
                .outputs
                .iter()
                .any(|id| !identifier(id) || self.env.contains_key(id))
        {
            return Err(invalid("invalid or shadowed derivation output"));
        }
        // The platform is a verbatim ATerm field. Reject delimiters that
        // would make the resulting file unreadable, but preserve whitespace.
        if self.system.is_empty()
            || self.system.contains(['\0', '"', '\\'])
            || self.builder.is_empty()
            || self.builder.contains('\0')
            || self.args.iter().any(|s| s.contains('\0'))
            || self
                .env
                .iter()
                .any(|(key, value)| key.contains('\0') || value.contains('\0'))
        {
            return Err(invalid("invalid derivation field"));
        }
        if self.sources.iter().any(|path| path_hash(path).is_none()) {
            return Err(invalid("invalid source path"));
        }
        for (path, input) in &self.inputs {
            if path_hash(path).is_none()
                || !path.ends_with(".drv")
                || input.outputs.is_empty()
                || input
                    .outputs
                    .iter()
                    .any(|id| !identifier(id) || *id == "drvPath")
            {
                return Err(invalid("invalid input derivation"));
            }
        }
        Ok(())
    }

    fn drv_path(&self, aterm: &str) -> Result<String> {
        let refs = self
            .inputs
            .keys()
            .chain(&self.sources)
            .copied()
            .collect::<Vec<_>>();
        identity::text(&format!("{}.drv", self.name), aterm.as_bytes(), &refs)
            .map_err(|_| invalid("invalid derivation store path"))
    }

    fn file_inputs(&self) -> String {
        let mut inputs = String::new();
        list(&mut inputs, &self.inputs, |s, (path, input)| {
            edge(s, path, &input.outputs)
        });
        inputs
    }

    fn fields(&self) -> String {
        let mut fields = String::new();
        list(&mut fields, self.sources.iter().copied(), quote);
        fields.push_str(",\"");
        fields.push_str(self.system);
        fields.push_str("\",");
        quote(&mut fields, self.builder);
        fields.push(',');
        list(&mut fields, self.args.iter().copied(), quote);
        fields
    }

    fn encoder(&self) -> Encoder<'_> {
        let mut entries = self
            .env
            .iter()
            .map(|(&key, &value)| (key, Some(value)))
            .collect::<BTreeMap<_, _>>();
        for id in &self.outputs {
            entries.insert(id, None);
        }
        let mut env = String::new();
        let mut outputs = Vec::with_capacity(self.outputs.len());
        list(&mut env, entries, |s, (key, value)| {
            s.push('(');
            quote(s, key);
            s.push(',');
            match value {
                Some(value) => quote(s, value),
                None => outputs.push((key, s.len())),
            }
            s.push(')');
        });
        Encoder {
            fields: self.fields(),
            env,
            outputs,
        }
    }

    /// Serialize a single fixed `out`. Preserve the supplied environment
    /// verbatim apart from inserting `out`: hash attributes may have been
    /// lowered into structured attributes or use a different hash encoding.
    pub fn compute_fixed(&self, hash: FixedHash) -> Result<ComputedFixed> {
        self.validate()?;
        if self.outputs.len() != 1 || !self.outputs.contains("out") {
            return Err(invalid("fixed derivation requires only out"));
        }
        let (method, bytes): (&str, &[u8]) = match &hash {
            FixedHash::Flat(h) => ("sha256", h),
            FixedHash::Nar(h) => ("r:sha256", h),
            FixedHash::FlatSha512(h) => ("sha512", h),
            FixedHash::NarSha512(h) => ("r:sha512", h),
            FixedHash::FlatSha1(h) => ("sha1", h),
            FixedHash::NarSha1(h) => ("r:sha1", h),
            FixedHash::FlatMd5(h) => ("md5", h),
            FixedHash::NarMd5(h) => ("r:md5", h),
        };
        let digest = identity::hex(bytes);
        let output = identity::FixedOutput::from_hash(self.name, hash)
            .map_err(|_| invalid("invalid fixed output path"))?;
        let paths = BTreeMap::from([("out".to_owned(), output.path.clone())]);
        let encoder = self.encoder();
        let encode = encoder.resolve(&paths, method, &digest);
        let aterm = encode(&self.file_inputs());
        Ok(ComputedFixed {
            drv_path: self.drv_path(&aterm)?,
            aterm,
            output,
        })
    }

    /// Compute the node bottom-up. The dependency hashes and references must
    /// come from the same graph as the paths embedded in arguments and env.
    pub fn compute(&self) -> Result<Computed> {
        self.validate()?;
        // Substitution can change sort order. Keep file and masked inputs
        // separately ordered and never silently drop a colliding selection.
        let mut hashes = BTreeMap::new();
        for input in self.inputs.values() {
            // The lowercase hex encoding has the same order as the digest bytes.
            // Distinct .drv paths may resolve to the same input hash.
            // Keep the paths separate in the file, union selections for masking.
            hashes
                .entry(input.input_hash)
                .or_insert_with(BTreeSet::new)
                .extend(input.outputs.iter().copied());
        }
        let mut masked_inputs = String::new();
        list(&mut masked_inputs, &hashes, |s, (key, ids)| {
            edge(s, &identity::hex(key), ids)
        });
        let encoder = self.encoder();
        let masked_hash = {
            let encode = encoder.resolve(&BTreeMap::new(), "", "");
            Sha256::digest(encode(&masked_inputs)).into()
        };
        let mut outputs = BTreeMap::new();
        for &id in &self.outputs {
            let path = identity::output(self.name, id, masked_hash)
                .map_err(|_| invalid("invalid derivation output path"))?;
            outputs.insert(id.to_owned(), path);
        }
        // Only the inputs change between the dependency hash and the file.
        // Quote the resolved outputs and environment once for both.
        let encode = encoder.resolve(&outputs, "", "");
        let input_hash = Sha256::digest(encode(&masked_inputs)).into();
        let aterm = encode(&self.file_inputs());
        let drv_path = self.drv_path(&aterm)?;
        Ok(Computed {
            aterm,
            drv_path,
            outputs,
            masked_hash,
            input_hash,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> Derivation<'_> {
        Derivation {
            name,
            system: "x86_64-linux",
            builder: "/dummy",
            outputs: BTreeSet::from(["out"]),
            args: vec![],
            env: BTreeMap::from([
                ("builder", "/dummy"),
                ("name", name),
                ("system", "x86_64-linux"),
            ]),
            inputs: BTreeMap::new(),
            sources: BTreeSet::new(),
        }
    }

    fn select<'a>(drv: &Computed, id: &'a str) -> Input<'a> {
        Input {
            input_hash: drv.input_hash,
            outputs: BTreeSet::from([id]),
        }
    }

    #[test]
    fn fixed_file_and_nar() {
        let mut drv = sample("fetch");
        let source = identity::text("source", b"fixture", &[]).unwrap();
        drv.sources.insert(&source);
        let dep = sample("dep").compute().unwrap();
        drv.inputs.insert(&dep.drv_path, select(&dep, "out"));
        let digest = [0xab; 32];
        for (hash, method, output) in [
            (
                FixedHash::Flat(digest),
                "sha256",
                identity::FixedOutput::flat("fetch", digest).unwrap(),
            ),
            (
                FixedHash::Nar(digest),
                "r:sha256",
                identity::FixedOutput::nar("fetch", digest).unwrap(),
            ),
        ] {
            let result = drv.compute_fixed(hash).unwrap();
            let expected = format!(
                r#"Derive([("out","{path}","{method}","{hex}")],[("{input}",["out"])],["{source}"],"x86_64-linux","/dummy",[],[("builder","/dummy"),("name","fetch"),("out","{path}"),("system","x86_64-linux")])"#,
                path = output.path,
                hex = "ab".repeat(32),
                input = dep.drv_path,
            );
            assert_eq!(result.aterm, expected);
            assert_eq!(
                result.drv_path,
                identity::text("fetch.drv", expected.as_bytes(), &[&dep.drv_path, &source])
                    .unwrap()
            );
            assert_eq!(result.output, output);
        }
    }

    #[test]
    fn fixed_changes_to_recipe_preserve_dependency_identity() {
        let mut drv = sample("fetch");
        let hash = FixedHash::Flat([0; 32]);
        let before = drv.compute_fixed(hash).unwrap();
        drv.env.insert("__json", r#"{"url":"file:///mirror"}"#);
        let after = drv.compute_fixed(hash).unwrap();
        assert_ne!(before.drv_path, after.drv_path);
        assert_eq!(before.output, after.output);
    }

    #[test]
    fn fixed_requires_exactly_one_unshadowed_out() {
        let mut drv = sample("fetch");
        let hash = FixedHash::Nar([0; 32]);
        drv.env.insert("out", "wrong");
        assert!(drv.compute_fixed(hash).is_err());
        drv.env.remove("out");
        drv.outputs.insert("dev");
        assert!(drv.compute_fixed(hash).is_err());
        drv.outputs.remove("out");
        assert!(drv.compute_fixed(hash).is_err());
    }

    // Synthetic derivations evaluated in a network-isolated Nix 2.36.0
    // local store. Compare file bytes via SHA-256 as well as both path types.
    #[test]
    fn nested_derivations() {
        let mut base = sample("sample");
        base.outputs.insert("dev");
        base.env.insert("outputs", "out dev");
        let a = base.compute().unwrap();
        assert_eq!(
            a.drv_path,
            "/nix/store/s4299bhazgaab3anj01sc5zlhj90afvi-sample.drv"
        );
        assert_eq!(
            a.outputs["dev"],
            "/nix/store/ww576i2rwhp2w0cfqamcpxrchvhzqjdp-sample-dev"
        );
        assert_eq!(
            crate::identity::hex(&Sha256::digest(&a.aterm)),
            "0bfef41097d4671e2dac67d1efbb34b069c7c54ede8c745911a27dcdc741383a"
        );

        let source = identity::text("a", b"x", &[]).unwrap();
        let x = format!("{}:{source}", a.outputs["dev"]);
        let mut next = sample("next");
        next.sources.insert(&source);
        next.inputs.insert(&a.drv_path, select(&a, "dev"));
        next.env.insert("x", &x);
        next.args = vec!["z", "a", "t\t\r\n\"\\λ"];
        let b = next.compute().unwrap();
        assert_eq!(
            b.drv_path,
            "/nix/store/rbvswyl30vj446zpdx6k9db1mlx35fi0-next.drv"
        );
        assert_eq!(
            b.outputs["out"],
            "/nix/store/0s5lcpbj2z1l81cwmjy33kdw6bf2nflm-next"
        );
        assert_eq!(
            crate::identity::hex(&Sha256::digest(&b.aterm)),
            "c5f5de478cc91a38333aa33109d11c17ee354d95a9ade3aad3d8fdf983d41067"
        );

        // Hash order differs from .drv path order.
        let x = format!("{}:{}", b.outputs["out"], a.outputs["out"]);
        let mut both = sample("final");
        both.inputs.insert(&a.drv_path, select(&a, "out"));
        both.inputs.insert(&b.drv_path, select(&b, "out"));
        both.env.insert("x", &x);
        let c = both.compute().unwrap();
        assert_eq!(
            c.drv_path,
            "/nix/store/233g7p7jr91gz04czgmpmvpqip58jgh2-final.drv"
        );
        assert_eq!(
            c.outputs["out"],
            "/nix/store/5g8x1am47bhyzq6d4ba3fixb2j1cxznn-final"
        );
        assert_eq!(
            crate::identity::hex(&Sha256::digest(&c.aterm)),
            "230aeaf69acc65e3d24b606c22ae16c30537c4db1f148a9a2a1d212b111fd20f"
        );
    }

    // Stock 2.36.0: two derivations with different tags supply the same
    // fixed output. The consumer includes both paths in its x variable.
    #[test]
    fn fixed_dependencies_share_a_masked_input() {
        let hash = Sha256::digest(b"payload").into();
        for (fixed, first, second, drv, out) in [
            (
                identity::FixedOutput::flat("demo", hash).unwrap(),
                "/nix/store/d69lcn878hv8j6bdhp72jz3dxk47r5dq-demo.drv",
                "/nix/store/w0spa1jknafd2bjjnfznhnm8m3d1f2ij-demo.drv",
                "/nix/store/zxhbig9754bbns3dkk3ci64nw4r52m12-next.drv",
                "/nix/store/d6samcqpkfz97jrmpvi0gffdjhk4s7n4-next",
            ),
            (
                identity::FixedOutput::nar("demo", hash).unwrap(),
                "/nix/store/540175smzdb3x977nmlnwqpfarsalgbl-demo.drv",
                "/nix/store/igh07wfhkfvcjm6id2md8rqr0yq55dl6-demo.drv",
                "/nix/store/d3j7qc37hha2hcj7zniyink2nmvcw75z-next.drv",
                "/nix/store/5ip8zxv5w6aq325vaz5wkds0yjf3z4ms-next",
            ),
        ] {
            let x = format!("{0}:{0}", fixed.path);
            let mut next = sample("next");
            next.env.insert("x", &x);
            for path in [first, second] {
                next.inputs.insert(
                    path,
                    Input {
                        input_hash: fixed.input_hash,
                        outputs: BTreeSet::from(["out"]),
                    },
                );
            }
            let computed = next.compute().unwrap();
            assert_eq!(computed.drv_path, drv);
            assert_eq!(computed.outputs["out"], out);
            next.inputs.remove(second);
            assert_eq!(next.compute().unwrap().outputs["out"], out);
        }
    }

    #[test]
    fn system_is_a_verbatim_platform_field() {
        let long = "z".repeat(212);
        for (system, path) in [
            (
                "a/b",
                "/nix/store/bm7qflbxb21rmp0fczglrfq7m22lf041-sample.drv",
            ),
            (
                long.as_str(),
                "/nix/store/ky5h2g4kgpq2anj654vpxc0gf4qlzz07-sample.drv",
            ),
            (
                "a\nb",
                "/nix/store/j6bldpw2cvxgi8yf06fcrqhsnjnd1nqa-sample.drv",
            ),
        ] {
            let mut drv = sample("sample");
            drv.system = system;
            drv.env.insert("system", system);
            assert_eq!(drv.compute().unwrap().drv_path, path);
        }
        for system in ["", "a\0b", "a\"b", "a\\b"] {
            let mut drv = sample("sample");
            drv.system = system;
            assert!(drv.compute().is_err());
        }
    }

    #[test]
    fn aliases_union_selected_outputs_only_in_the_masked_derivation() {
        // Two fetch recipes supply identical bytes to a multi-output node.
        let fixed = identity::FixedOutput::flat("demo", Sha256::digest(b"payload").into()).unwrap();
        let middle = |fetch| {
            let mut spec = sample("middle");
            spec.outputs.insert("dev");
            spec.env.insert("outputs", "out dev");
            spec.env.insert("x", &fixed.path);
            spec.inputs.insert(
                fetch,
                Input {
                    input_hash: fixed.input_hash,
                    outputs: BTreeSet::from(["out"]),
                },
            );
            spec.compute().unwrap()
        };
        let a = middle("/nix/store/d69lcn878hv8j6bdhp72jz3dxk47r5dq-demo.drv");
        let b = middle("/nix/store/w0spa1jknafd2bjjnfznhnm8m3d1f2ij-demo.drv");
        assert_ne!(a.drv_path, b.drv_path);
        assert_eq!(a.input_hash, b.input_hash);
        let x = format!("{}:{}", a.outputs["out"], b.outputs["dev"]);
        let mut parent = sample("final");
        parent.env.insert("x", &x);
        parent.inputs.insert(&a.drv_path, select(&a, "out"));
        parent.inputs.insert(&b.drv_path, select(&b, "dev"));
        let split = parent.compute().unwrap();
        assert_eq!(
            split.drv_path,
            "/nix/store/7nhj2ldiqzg5r45slnc56dmmh83h6qz5-final.drv"
        );
        assert_eq!(
            split.outputs["out"],
            "/nix/store/3db4pshnqmhisniangaallz8rsl6bqhi-final"
        );
        parent.inputs.remove(b.drv_path.as_str());
        parent
            .inputs
            .get_mut(a.drv_path.as_str())
            .unwrap()
            .outputs
            .insert("dev");
        let joined = parent.compute().unwrap();
        assert_eq!(
            joined.drv_path,
            "/nix/store/cbs7hsvf9hc1jc9036nfk8x7w3w6lwdm-final.drv"
        );
        assert_eq!(joined.input_hash, split.input_hash);
        assert_eq!(joined.outputs, split.outputs);
    }

    #[test]
    fn structured_attributes_are_verbatim() {
        let mut spec = sample("attrs");
        let attrs =
            r#"{"builder":"/dummy","foo":{"flag":true},"name":"attrs","system":"x86_64-linux"}"#;
        spec.env = BTreeMap::from([("__json", attrs)]);
        let drv = spec.compute().unwrap();
        assert_eq!(
            drv.drv_path,
            "/nix/store/nymdbswn2s9sya13mdy53rcflijbd6gp-attrs.drv"
        );
        assert_eq!(
            drv.outputs["out"],
            "/nix/store/js093ryv9dn6ywnx16iks4wqpwra0h98-attrs"
        );
        let spaced = format!(" {attrs}");
        spec.env.insert("__json", &spaced);
        assert_ne!(spec.compute().unwrap().input_hash, drv.input_hash);
    }

    #[test]
    fn quote_preserves_utf8_around_adjacent_escapes() {
        let mut result = String::new();
        quote(&mut result, "");
        assert_eq!(result, "\"\"");
        quote(&mut result, "λ\n\r\t\"\\🦀");
        assert_eq!(result, r#""""λ\n\r\t\"\\🦀""#);
    }

    #[test]
    fn output_slots_preserve_empty_and_escaped_environment_values() {
        let mut drv = sample("demo");
        drv.outputs.insert("dev");
        drv.env = BTreeMap::from([("a", ""), ("middle", "λ\n\""), ("z", "🦀")]);
        let encoder = drv.encoder();
        let masked = encoder.resolve(&BTreeMap::new(), "", "")("[]");
        assert!(
            masked.ends_with(r#"[("a",""),("dev",""),("middle","λ\n\""),("out",""),("z","🦀")])"#)
        );
        let paths = BTreeMap::from([
            ("out".to_owned(), "/output".to_owned()),
            ("dev".to_owned(), "/headers".to_owned()),
        ]);
        let resolved = encoder.resolve(&paths, "", "")("[]");
        assert!(resolved.ends_with(
            r#"[("a",""),("dev","/headers"),("middle","λ\n\""),("out","/output"),("z","🦀")])"#
        ));
    }

    #[test]
    fn invalid_fields_do_not_get_an_identity() {
        let mut drv = sample("sample");
        drv.env.insert("out", "stale");
        assert!(drv.compute().is_err());
        drv.env.remove("out");
        drv.sources.insert("/tmp/input");
        assert!(drv.compute().is_err());
        drv.sources.clear();
        let a = drv.compute().unwrap();
        drv.inputs.insert(&a.outputs["out"], select(&a, "out"));
        assert!(drv.compute().is_err());
        drv.inputs.clear();
        drv.inputs.insert(&a.drv_path, select(&a, "bad:key"));
        assert!(drv.compute().is_err());
        drv.inputs.clear();
        drv.args.push("embed\0nul");
        assert!(drv.compute().is_err());
        drv.args.clear();
        drv.outputs.clear();
        assert!(drv.compute().is_err());
    }
}
