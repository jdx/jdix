//! `mkComposerVendor`: the unpacked packages with Composer's records of them.
use super::*;
use serde::Deserialize;

const VENDOR_NAME: &str = "app-composer-vendor-1.0";
const VENDOR_TOOLS: &str = "/nix/store/33333333333333333333333333333333-composer-2.8.11 /nix/store/33333333333333333333333333333333-php-8.3.1 /nix/store/33333333333333333333333333333333-composer-vendor-hook.sh";
const VERSIONS_URL: &str =
    "https://raw.githubusercontent.com/composer/composer/2.8.11/src/Composer/InstalledVersions.php";
const VERSIONS: &str = "<?php class InstalledVersions {}";
/// Only the older version of the hook has these two.
const LOADER_URL: &str = "https://raw.githubusercontent.com/composer/composer/2.8.11/src/Composer/Autoload/ClassLoader.php";
const LICENSE_URL: &str = "https://raw.githubusercontent.com/composer/composer/2.8.11/LICENSE";
const PROJECT: &str = r#"{
    "name": "Acme/App",
    "type": "project",
    "require": { "acme/one": "^1.0" },
    "provide": { "acme/log-implementation": "2.0" },
    "ratio": 0.5
}"#;
const SHELL_URL: &str = "https://example.invalid/shell.zip";
const DEBUG_URL: &str = "https://example.invalid/debug.zip";

/// Not in the order in which Composer dumps the keys, or the packages.
const VENDOR_LOCK: &str = r#"{
    "content-hash": "0",
    "packages": [
        {
            "version": "v1.2.0",
            "name": "acme/One",
            "type": "Library",
            "bin": ["/bin/run", "bin/missing"],
            "require-dev": { "tools/debug": "*" },
            "require": { "php": ">=8", "Acme/Meta": "^1.0" },
            "replace": { "acme/old": "self.version", "acme/one": "*" },
            "provide": {
                "acme/log-implementation": "1.0|3.0",
                "ext-json": "*",
                "composer-runtime-api": "2"
            },
            "suggest": { "z/z": "for z", "a/a": "self.version" },
            "dist": {
                "url": "https://api.github.com/repos/acme/one-src/zipball/0123456789abcdef0123456789abcdef01234567",
                "type": "zip",
                "shasum": "",
                "reference": "0123456789abcdef0123456789abcdef01234567"
            },
            "source": {
                "reference": "0123456789abcdef0123456789abcdef01234567",
                "type": "git",
                "url": "https:\/\/github.com/acme/one-src.git"
            },
            "autoload": { "psr-4": { "Acme\\One\\": "src/", "": [] }, "files": [] },
            "extra": { "weight": 2.50, "size": 1e2 },
            "scripts": { "test": "phpunit" },
            "license": "MIT",
            "keywords": ["z", "Caché", "a"],
            "homepage": "",
            "description": "It's \"one\"\n",
            "support": { "issues": "https://example.invalid/issues" },
            "abandoned": "acme/two",
            "unknown": 1.5,
            "notification-url": "https://packagist.org/downloads/",
            "time": "2024-01-02T03:04:05+00:00"
        },
        {
            "name": "acme/meta",
            "version": "1.0.0-beta.2",
            "type": "metapackage",
            "source": { "type": "git", "url": "https://example.invalid/meta.git", "reference": "77" }
        },
        {
            "name": "composer/shell",
            "version": "3.0",
            "dist": { "type": "zip", "url": "https://example.invalid/shell.zip", "reference": null },
            "abandoned": true
        }
    ],
    "packages-dev": [
        {
            "name": "tools/debug",
            "version": "2",
            "replace": { "tools/trace": "1.0" },
            "dist": { "type": "zip", "url": "https://example.invalid/debug.zip" }
        }
    ],
    "aliases": []
}"#;

const INSTALLED_JSON: &str = r#"{
    "packages": [
        {
            "name": "acme/One",
            "version": "v1.2.0",
            "version_normalized": "1.2.0.0",
            "source": {
                "type": "git",
                "url": "https://github.com/acme/one-src.git",
                "reference": "0123456789abcdef0123456789abcdef01234567"
            },
            "dist": {
                "type": "zip",
                "url": "https://api.github.com/repos/acme/one-src/zipball/0123456789abcdef0123456789abcdef01234567",
                "reference": "0123456789abcdef0123456789abcdef01234567",
                "shasum": ""
            },
            "require": {
                "acme/meta": "^1.0",
                "php": ">=8"
            },
            "provide": {
                "acme/log-implementation": "1.0|3.0",
                "composer-runtime-api": "2",
                "ext-json": "*"
            },
            "replace": {
                "acme/old": "self.version"
            },
            "require-dev": {
                "tools/debug": "*"
            },
            "suggest": {
                "a/a": "v1.2.0",
                "z/z": "for z"
            },
            "time": "2024-01-02T03:04:05+00:00",
            "bin": [
                "bin/run",
                "bin/missing"
            ],
            "type": "library",
            "extra": {
                "weight": 2.5,
                "size": 100
            },
            "installation-source": "dist",
            "autoload": {
                "psr-4": {
                    "Acme\\One\\": "src/",
                    "": []
                },
                "files": []
            },
            "notification-url": "https://packagist.org/downloads/",
            "scripts": {
                "test": [
                    "phpunit"
                ]
            },
            "license": [
                "MIT"
            ],
            "description": "It's \"one\"\n",
            "keywords": [
                "Caché",
                "a",
                "z"
            ],
            "support": {
                "issues": "https://example.invalid/issues"
            },
            "abandoned": "acme/two",
            "install-path": "../acme/One"
        },
        {
            "name": "acme/meta",
            "version": "1.0.0-beta.2",
            "version_normalized": "1.0.0.0-beta2",
            "source": {
                "type": "git",
                "url": "https://example.invalid/meta.git",
                "reference": "77"
            },
            "type": "metapackage",
            "install-path": null
        },
        {
            "name": "composer/shell",
            "version": "3.0",
            "version_normalized": "3.0.0.0",
            "dist": {
                "type": "zip",
                "url": "https://example.invalid/shell.zip"
            },
            "type": "library",
            "installation-source": "dist",
            "abandoned": true,
            "install-path": "./shell"
        }
    ],
    "dev": false,
    "dev-package-names": []
}
"#;

const INSTALLED_PHP: &str = r"<?php return array(
    'root' => array(
        'name' => 'acme/app',
        'pretty_version' => '1.0',
        'version' => '1.0.0.0',
        'reference' => null,
        'type' => 'project',
        'install_path' => __DIR__ . '/../../',
        'aliases' => array(),
        'dev' => false,
    ),
    'versions' => array(
        'acme/app' => array(
            'pretty_version' => '1.0',
            'version' => '1.0.0.0',
            'reference' => null,
            'type' => 'project',
            'install_path' => __DIR__ . '/../../',
            'aliases' => array(),
            'dev_requirement' => false,
        ),
        'acme/log-implementation' => array(
            'dev_requirement' => false,
            'provided' => array(
                0 => '1.0|3.0',
                1 => '2.0',
            ),
        ),
        'acme/meta' => array(
            'pretty_version' => '1.0.0-beta.2',
            'version' => '1.0.0.0-beta2',
            'reference' => '77',
            'type' => 'metapackage',
            'install_path' => null,
            'aliases' => array(),
            'dev_requirement' => false,
        ),
        'acme/old' => array(
            'dev_requirement' => false,
            'replaced' => array(
                0 => 'v1.2.0',
            ),
        ),
        'acme/one' => array(
            'pretty_version' => 'v1.2.0',
            'version' => '1.2.0.0',
            'reference' => '0123456789abcdef0123456789abcdef01234567',
            'type' => 'library',
            'install_path' => __DIR__ . '/../acme/One',
            'aliases' => array(),
            'dev_requirement' => false,
        ),
        'composer/shell' => array(
            'pretty_version' => '3.0',
            'version' => '3.0.0.0',
            'reference' => null,
            'type' => 'library',
            'install_path' => __DIR__ . '/./shell',
            'aliases' => array(),
            'dev_requirement' => false,
        ),
    ),
);
";

/// What `packages-dev` adds to the records.
fn with_dev(json: &str, php: &str) -> (String, String) {
    let entry = r#",
        {
            "name": "tools/debug",
            "version": "2",
            "version_normalized": "2.0.0.0",
            "dist": {
                "type": "zip",
                "url": "https://example.invalid/debug.zip"
            },
            "replace": {
                "tools/trace": "1.0"
            },
            "type": "library",
            "installation-source": "dist",
            "install-path": "../tools/debug"
        }
    ],
    "dev": true,
    "dev-package-names": [
        "tools/debug"
    ]
}
"#;
    let end = json.find("\n    ],\n    \"dev\"").unwrap();
    let versions = r"        'tools/debug' => array(
            'pretty_version' => '2',
            'version' => '2.0.0.0',
            'reference' => null,
            'type' => 'library',
            'install_path' => __DIR__ . '/../tools/debug',
            'aliases' => array(),
            'dev_requirement' => true,
        ),
        'tools/trace' => array(
            'dev_requirement' => true,
            'replaced' => array(
                0 => '1.0',
            ),
        ),
    ),
);
";
    let php = php.replace("'dev' => false", "'dev' => true");
    let php = php.strip_suffix("    ),\n);\n").unwrap();
    (
        format!("{}{entry}", &json[..end]),
        format!("{php}{versions}"),
    )
}

fn shell_zip() -> Vec<u8> {
    zip(&[("shell/shell.php", 0o644, "<?php shell();")])
}

fn vendor_get(url: &str) -> io::Result<Cursor<Vec<u8>>> {
    Ok(Cursor::new(match url {
        // `bin/run` is not executable in the archive.
        ONE_URL => zip(&[("one/bin/run", 0o644, "run"), ("one/one.php", 0o644, "1")]),
        SHELL_URL => shell_zip(),
        DEBUG_URL => dev_zip(),
        VERSIONS_URL => VERSIONS.into(),
        LOADER_URL => "<?php class ClassLoader {}".into(),
        LICENSE_URL => "license".into(),
        other => return Err(io::Error::new(io::ErrorKind::NotFound, other.to_owned())),
    }))
}

fn vendor_hash(dev: bool) -> FixedHash {
    let (json, php) = if dev {
        with_dev(INSTALLED_JSON, INSTALLED_PHP)
    } else {
        (INSTALLED_JSON.into(), INSTALLED_PHP.into())
    };
    vendor_hash_of(VENDOR_LOCK, json, php, dev)
}

fn vendor_hash_of(lock: &str, json: String, php: String, dev: bool) -> FixedHash {
    use Node::{Dir, Executable, File, Text};
    let one = Dir(vec![
        ("bin", Dir(vec![("run", Executable("run"))])),
        ("one.php", File("1")),
    ]);
    let composer = Dir(vec![
        ("InstalledVersions.php", File(VERSIONS)),
        ("installed.json", Text(json)),
        ("installed.php", Text(php)),
        ("shell", Dir(vec![("shell.php", File("<?php shell();"))])),
    ]);
    let mut vendor = vec![("acme", Dir(vec![("One", one)])), ("composer", composer)];
    if dev {
        let files = Dir(vec![("dev.php", File("<?php dev();"))]);
        vendor.push(("tools", Dir(vec![("debug", files)])));
    }
    hash(&Dir(vec![
        ("composer.json", File(PROJECT)),
        ("composer.lock", Text(lock.into())),
        ("vendor", Dir(vendor)),
    ]))
}

/// `mkComposerVendor` as nixpkgs generates it without structured attributes.
fn vendor(hash: FixedHash) -> Value {
    let mut drv = deps(hash);
    drv["name"] = json!(VENDOR_NAME);
    let env = drv["env"].as_object_mut().unwrap();
    env.insert("name".into(), json!(VENDOR_NAME));
    env.insert("version".into(), json!("1.0"));
    env.insert("nativeBuildInputs".into(), json!(VENDOR_TOOLS));
    let out = FixedOutput::from_hash(VENDOR_NAME, hash).unwrap().path;
    env.insert("out".into(), json!(out));
    for key in [
        "composerNoPlugins",
        "composerNoScripts",
        "composerStrictValidation",
    ] {
        env.insert(key.into(), json!("1"));
    }
    drv
}

fn structured_vendor(drv: Value) -> Value {
    let mut drv = structured(drv);
    let attrs = &mut drv["structuredAttrs"];
    for key in ["composerNoPlugins", "composerNoScripts"] {
        attrs[key] = json!(true);
    }
    attrs["nativeBuildInputs"] = json!(VENDOR_TOOLS.split(' ').collect::<Vec<_>>());
    drv
}

#[test]
fn realizes_a_vendor_directory() {
    let drv = vendor(vendor_hash(false));
    let mut dev = vendor(vendor_hash(true));
    dev["env"]["composerNoDev"] = json!("");
    for (drv, dev, lock_file) in [
        (drv.clone(), false, false),
        (structured_vendor(drv.clone()), false, false),
        (with_lock_file(drv), false, true),
        (dev, true, false),
    ] {
        let dirs = Dirs::new();
        let lock = if lock_file { "{}" } else { VENDOR_LOCK };
        let inputs = dirs.source(
            &[("composer.json", PROJECT), ("composer.lock", lock)],
            lock_file.then_some(VENDOR_LOCK),
        );
        let mut requested = Vec::new();
        let out = dirs.realize(&drv, &inputs, |url| {
            requested.push(url.to_owned());
            vendor_get(url)
        });
        let out = out.unwrap().object;
        let urls = [VERSIONS_URL, ONE_URL, SHELL_URL, DEBUG_URL];
        assert_eq!(requested, urls[..if dev { 4 } else { 3 }]);
        // The output hash covers every path and mode. Nothing else stays.
        assert_eq!(fs::read_dir(out.path.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn records_branches_and_their_aliases() {
    let edit = |text: &str, edits: &[(&str, &str)]| {
        edits.iter().fold(text.to_owned(), |text, (from, to)| {
            assert_eq!(text.matches(from).count(), 1, "{from}");
            text.replace(from, to)
        })
    };
    // The URL of the archive has the commit, so it doesn't matter where the branch is now.
    let lock = edit(
        VENDOR_LOCK,
        &[
            (r#""version": "v1.2.0""#, r#""version": "dev-main""#),
            (
                r#"{ "weight": 2.50, "size": 1e2 }"#,
                r#"{ "branch-alias": { "dev-main": "2.1.x-dev" } }"#,
            ),
            ("1.0.0-beta.2", "5.2.x-dev"),
        ],
    );
    let json = edit(
        INSTALLED_JSON,
        &[
            (r#""version": "v1.2.0""#, r#""version": "dev-main""#),
            ("1.2.0.0", "dev-main"),
            (r#""a/a": "v1.2.0""#, r#""a/a": "dev-main""#),
            (
                r#""weight": 2.5,
                "size": 100
"#,
                r#""branch-alias": {
                    "dev-main": "2.1.x-dev"
                }
"#,
            ),
            ("1.0.0-beta.2", "5.2.x-dev"),
            ("1.0.0.0-beta2", "5.2.9999999.9999999-dev"),
        ],
    );
    let php = edit(
        INSTALLED_PHP,
        &[
            (
                "                0 => 'v1.2.0',\n",
                "                0 => '2.1.x-dev',\n                1 => 'dev-main',\n",
            ),
            ("=> 'v1.2.0'", "=> 'dev-main'"),
            ("1.2.0.0", "dev-main"),
            (
                "__DIR__ . '/../acme/One',\n            'aliases' => array(),\n",
                "__DIR__ . '/../acme/One',
            'aliases' => array(
                0 => '2.1.x-dev',
            ),\n",
            ),
            ("1.0.0-beta.2", "5.2.x-dev"),
            ("1.0.0.0-beta2", "5.2.9999999.9999999-dev"),
        ],
    );
    let drv = vendor(vendor_hash_of(&lock, json, php, false));
    let dirs = Dirs::new();
    let inputs = dirs.source(
        &[("composer.json", PROJECT), ("composer.lock", &lock)],
        None,
    );
    dirs.realize(&drv, &inputs, vendor_get).unwrap();
}

/// Composer writes the normalized version of a lockfile that has one.
#[test]
fn keeps_the_normalized_versions_of_a_lockfile() {
    let version = r#""version": "1.0.0-beta.2""#;
    let lock = |normalized: &str| {
        let both = format!(r#"{version}, "version_normalized": {normalized}"#);
        assert!(VENDOR_LOCK.contains(version));
        VENDOR_LOCK.replace(version, &both)
    };
    let realize = |lock: &str, written: &str| {
        let written = |text: &str| text.replace("1.0.0.0-beta2", written);
        let (json, php) = (written(INSTALLED_JSON), written(INSTALLED_PHP));
        let dirs = Dirs::new();
        let files = [("composer.json", PROJECT), ("composer.lock", lock)];
        let inputs = dirs.source(&files, None);
        let drv = vendor(vendor_hash_of(lock, json, php, false));
        dirs.realize(&drv, &inputs, vendor_get).map(|_| ())
    };
    for (normalized, written) in [
        (r#""1.0.0.0-patch1""#, "1.0.0.0-patch1"),
        (r#""1.0.0.0-beta2""#, "1.0.0.0-beta2"),
        // Composer normalizes the version again.
        (r#""9999999-dev""#, "1.0.0.0-beta2"),
        ("1", "1.0.0.0-beta2"),
        (r#""dev-main""#, "dev-main"),
        (r#""1.0.0.0-dev""#, "1.0.0.0-dev"),
    ] {
        realize(&lock(normalized), written).unwrap();
    }
    for normalized in ["1.0", "1.x-dev", "main", ""] {
        let error = realize(&lock(&format!("{normalized:?}")), "").unwrap_err();
        let reason = format!("has version {normalized:?} of acme/meta");
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(&reason)),
            "{error}"
        );
    }
}

/// A project and packages with each kind of autoload rule and binary.
#[derive(Deserialize)]
struct Autoloader {
    project: BTreeMap<String, String>,
    archives: BTreeMap<String, BTreeMap<String, Contents>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Contents {
    File(String),
    /// With the word `executable` before the text.
    Executable((String, String)),
}

fn archive_zip(archive: &BTreeMap<String, Contents>) -> Vec<u8> {
    let entries: Vec<_> = archive
        .iter()
        .map(|(name, contents)| match contents {
            Contents::File(text) => (name.as_str(), 0o644, text.as_str()),
            Contents::Executable((_, text)) => (name.as_str(), 0o755, text.as_str()),
        })
        .collect();
    zip(&entries)
}

/// The hashes are of what Composer 2.8.11 on PHP 8.3 writes for this project
/// with the options of nixpkgs 25.11. Only the files that it copies from its own
/// sources are replaced.
#[test]
fn realizes_a_vendor_directory_with_an_autoloader() {
    let fixture: Autoloader =
        serde_json::from_str(include_str!("../fixtures/composer-autoloader.json")).unwrap();
    let mut files = Vec::<(&'static str, &str)>::new();
    for (path, text) in &fixture.project {
        files.push((path.clone().leak(), text));
    }
    // By directory, as in an archive.
    files.sort_by(|(a, _), (b, _)| a.split('/').cmp(b.split('/')));
    for (hash, no_dev) in [
        (
            "66e57c34b5be1b551634b329a37edadeadd62fc75292c6214390689127ed94ef",
            "",
        ),
        (
            "876a34fbedcc583b25020324d71fbf9793253a9fae4cbd45756934f198dca284",
            "1",
        ),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(&files, None);
        let hash = hex::decode(hash).unwrap().try_into().unwrap();
        let mut drv = vendor(FixedHash::Nar(hash));
        drv["env"]["composerNoDev"] = json!(no_dev);
        let result = dirs.realize(&drv, &inputs, |url| {
            let Some(archive) = fixture.archives.get(url) else {
                return vendor_get(url);
            };
            Ok(Cursor::new(archive_zip(archive)))
        });
        result.unwrap();
    }
    // The hook has another version since Composer 2.10.
    let dirs = Dirs::new();
    let inputs = dirs.source(&files, None);
    let mut drv = vendor(vendor_hash(false));
    let tools = VENDOR_TOOLS.replace("composer-2.8.11", "composer-2.10.0");
    drv["env"]["nativeBuildInputs"] = json!(tools);
    let result = dirs.realize(&drv, &inputs, |url| match fixture.archives.get(url) {
        Some(archive) => Ok(Cursor::new(archive_zip(archive))),
        None => {
            assert!(!url.ends_with("ClassLoader.php"));
            Ok(Cursor::new(b"<?php".to_vec()))
        }
    });
    assert!(result.unwrap_err().to_string().contains("hash mismatch"));
}

/// Composer stops there as well.
#[test]
fn rejects_missing_classmap_paths() {
    let from = r#""type": "project""#;
    let to = r#""type": "project", "autoload": {"classmap": ["gone"]}"#;
    let dirs = Dirs::new();
    let project = PROJECT.replacen(from, to, 1);
    let files = [("composer.json", &*project), ("composer.lock", VENDOR_LOCK)];
    let inputs = dirs.source(&files, None);
    let drv = vendor(vendor_hash(false));
    let error = dirs.realize(&drv, &inputs, vendor_get).unwrap_err();
    let reason = "classmap path \"gone\" is not there";
    assert!(error.to_string().contains(reason), "{error}");
}

#[test]
fn rejects_other_archives_and_sources_of_composer() {
    let dirs = Dirs::new();
    let files = [("composer.json", PROJECT), ("composer.lock", VENDOR_LOCK)];
    let inputs = dirs.source(&files, None);
    let drv = vendor(vendor_hash(false));
    let large = vec![b' '; (1 << 20) + 1];
    let outside = zip(&[("a/bin/run", 0o120_777, "../../../../composer.json")]);
    for (url, bytes, reason) in [
        (VERSIONS_URL, b"<?php".to_vec(), "hash mismatch"),
        (VERSIONS_URL, large, "exceeds 1 MiB"),
        (SHELL_URL, dev_zip(), "hash mismatch"),
        (ONE_URL, outside, "outside of its package"),
    ] {
        let error = dirs.realize(&drv, &inputs, |requested| {
            if requested == url {
                Ok(Cursor::new(bytes.clone()))
            } else {
                vendor_get(requested)
            }
        });
        let error = error.unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

/// Links that lead back to a directory give each of its files 41 paths of up to
/// 20 KB, 400 MB in all. The directory's own path is short enough for macOS.
#[test]
fn bounds_the_paths_that_links_make() {
    let deep = [["d"; 250].concat().as_str(); 2].join("/");
    let link = format!("one/{deep}/l");
    let mut entries = vec![(&*link, 0o120_777, "../..")];
    let files: Vec<_> = (0..1000).map(|n| format!("one/{n}.php")).collect();
    entries.extend(files.iter().map(|file| (&**file, 0o644, "")));
    let archive = zip(&entries);
    let rules = r#""autoload": { "psr-4": { "Acme\\One\\": "src/", "": [] }, "files": [] }"#;
    assert!(VENDOR_LOCK.contains(rules));
    let lock = VENDOR_LOCK.replace(rules, r#""autoload": { "classmap": [""] }"#);
    let dirs = Dirs::new();
    let files = [("composer.json", PROJECT), ("composer.lock", &*lock)];
    let inputs = dirs.source(&files, None);
    let drv = vendor(vendor_hash(false));
    let error = dirs.realize(&drv, &inputs, |url| match url {
        ONE_URL => Ok(Cursor::new(archive.clone())),
        _ => vendor_get(url),
    });
    let error = error.unwrap_err();
    let reason = "the paths of the files for the autoloader exceed 256 MiB";
    assert!(
        matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
        "{error}"
    );
}

/// A namespace with many directories was copied for each of them.
#[test]
fn bounds_what_a_lockfile_repeats() {
    let rules = r#""autoload": { "psr-4": { "Acme\\One\\": "src/", "": [] }, "files": [] }"#;
    assert!(VENDOR_LOCK.contains(rules));
    let autoload = json!({ format!("{}\\", "N".repeat(100_000)): vec!["a"; 1000] });
    let autoload = format!(r#""autoload": {{ "psr-4": {autoload} }}"#);
    let lock = VENDOR_LOCK.replace(rules, &autoload);
    let dirs = Dirs::new();
    let files = [("composer.json", PROJECT), ("composer.lock", &*lock)];
    let inputs = dirs.source(&files, None);
    let error = dirs.realize(&vendor(vendor_hash(false)), &inputs, vendor_get);
    let error = error.unwrap_err();
    let reason = "needs over 64 MiB for links, binaries and autoload rules";
    assert!(
        matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
        "{error}"
    );
}

/// The path in a proxy, without the link before the `..`, is of another file
/// than the one that the kernel finds. That one must not be opened, whatever it is.
#[test]
fn reads_no_binary_through_another_path() {
    let outside = tempfile::tempdir().unwrap();
    let fifo = outside.path().join("fifo");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(status.unwrap().success());
    let bin = r#"["/bin/run", "bin/missing"]"#;
    assert!(VENDOR_LOCK.contains(bin));
    let lock = VENDOR_LOCK.replace(bin, r#"["l/../x"]"#);
    let drv = vendor(vendor_hash(false));
    for target in ["/etc", "../../../composer.json", fifo.to_str().unwrap()] {
        let dirs = Dirs::new();
        let files = [("composer.json", PROJECT), ("composer.lock", &*lock)];
        let inputs = dirs.source(&files, None);
        let error = dirs.realize(&drv, &inputs, |url| match url {
            ONE_URL => Ok(Cursor::new(zip(&[
                ("one/d/e/file", 0o644, ""),
                ("one/d/x", 0o644, "run"),
                ("one/l", 0o120_777, "d/e"),
                ("one/x", 0o120_777, target),
            ]))),
            _ => vendor_get(url),
        });
        let error = error.unwrap_err();
        let reason = "has a binary that is not the file at \"acme/One/x\"";
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{target}: {error}"
        );
    }
}

#[test]
fn fails_closed_on_unsupported_vendor_derivations() {
    let dirs = Dirs::new();
    let files = [("composer.json", PROJECT), ("composer.lock", VENDOR_LOCK)];
    let inputs = dirs.source(&files, None);
    let drv = vendor(vendor_hash(false));
    let composer1 = VENDOR_TOOLS.replace("composer-2.8.11", "composer-1.10.27");
    for (key, value, reason) in [
        ("postInstall", "touch $out/x", "postInstall is unsupported"),
        ("buildPhase", "composer install", "buildPhase"),
        ("nativeBuildInputs", &composer1, "requires a release of"),
        ("version", "dev-main", "has version \"dev-main\""),
        (
            "COMPOSER_DISABLE_NETWORK",
            "1",
            "composerVendorHook COMPOSER_DISABLE_NETWORK",
        ),
    ] {
        let mut drv = drv.clone();
        drv["env"][key] = json!(value);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(
            matches!(&error, BuildError::Unsupported(text) if text.contains(reason)),
            "{key}: {error}"
        );
    }
}

#[test]
fn fails_closed_on_projects_that_composer_installs_otherwise() {
    let drv = vendor(vendor_hash(false));
    let mut plugins = drv.clone();
    plugins["env"]["composerNoPlugins"] = json!("");
    let mut scripts = drv.clone();
    scripts["env"]["composerNoScripts"] = json!("");
    let kind = r#""type": "metapackage""#;
    let long = format!(r#""version": "1.0+{}""#, "b".repeat(252));
    for (drv, from, to, reason) in [
        (
            &drv,
            r#""type": "project""#,
            r#""config": {"vendor-dir": "lib"}"#,
            "another vendor-dir",
        ),
        (
            &drv,
            r#""type": "project""#,
            &long,
            "has a version with more than 255 bytes",
        ),
        (
            &drv,
            r#""type": "project""#,
            r#""config": {"bin-dir": "~/bin"}"#,
            "unusual bin-dir",
        ),
        (
            &drv,
            r#""type": "project""#,
            r#""config": {"bin-compat": "full"}"#,
            "bin-compat full",
        ),
        (
            &drv,
            r#""type": "project""#,
            r#""extra": {"installer-paths": {"a": []}}"#,
            "installer-paths",
        ),
        (
            &scripts,
            r#""type": "project""#,
            r#""scripts": {"post-install-cmd": "x"}"#,
            "without composerNoScripts",
        ),
        (
            &plugins,
            r#""type": "Library""#,
            r#""type": "composer-plugin""#,
            "without composerNoPlugins",
        ),
        (
            &drv,
            "1.0.0-beta.2",
            "main-dev",
            "has version \"main-dev\" of acme/meta",
        ),
        (
            &drv,
            kind,
            r#""type": "metapackage", "target-dir": "x""#,
            "has a target-dir of acme/meta",
        ),
        (
            &drv,
            kind,
            r#""type": "metapackage", "time": "2024-01-02""#,
            "has an unusual time of acme/meta",
        ),
        (
            &drv,
            r#""aliases": []"#,
            r#""aliases": [{}]"#,
            "has aliases",
        ),
    ] {
        assert!(
            PROJECT.contains(from) || VENDOR_LOCK.contains(from),
            "{from}"
        );
        let dirs = Dirs::new();
        let project = PROJECT.replacen(from, to, 1);
        let lock = VENDOR_LOCK.replacen(from, to, 1);
        let files = [("composer.json", &*project), ("composer.lock", &*lock)];
        let inputs = dirs.source(&files, None);
        let error = dirs.realize(drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
    for (files, reason) in [
        (
            &[("composer.lock", VENDOR_LOCK)][..],
            "src has no composer.json",
        ),
        (
            &[
                ("composer.json", PROJECT),
                ("composer.lock", VENDOR_LOCK),
                ("vendor", ""),
            ],
            "already has a vendor directory",
        ),
    ] {
        let dirs = Dirs::new();
        let inputs = dirs.source(files, None);
        let error = dirs.realize(&drv, &inputs, no_download).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}
