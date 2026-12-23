//! What Composer puts in `vendor/bin` for a binary of a package: a file that
//! runs it.

use super::export_string;
use super::templates::{PHP_PROXY, SHELL_PROXY, STREAM_PROXY, fill};

/// How much of a binary decides on its proxy.
pub(super) const HEAD: u64 = 500;

/// The proxy of the binary at `path` in `vendor`, which starts with `head`.
/// Nothing if its `#!` line is not text.
pub(super) fn proxy(path: &str, head: &[u8], composer: [u32; 3]) -> Option<String> {
    let (interpreter, rest) = match head.iter().position(|b| *b == b'\n') {
        Some(end) if head.starts_with(b"#!") => head.split_at(end + 1),
        _ => (&[][..], head),
    };
    let blank = |b: &u8| matches!(b, b'\r' | b'\n' | b'\t' | b' ');
    let start = rest.iter().take_while(|b| blank(b)).count();
    if !rest[start..].starts_with(b"<?php") {
        return Some(shell(path, composer));
    }

    let bin_path = format!("__DIR__ . '/..'.{}", export_string(&format!("/{path}")));
    let mut globals = "$GLOBALS['_composer_bin_dir'] = __DIR__;\n\
        $GLOBALS['_composer_autoload_path'] = __DIR__ . '/..'.'/autoload.php';\n"
        .to_owned();
    let mut hacks = ["", ""];
    // PHPUnit runs itself again and must not see the proxy.
    if path == "phpunit/phpunit/phpunit" {
        globals += &format!(
            "$GLOBALS['__PHPUNIT_ISOLATION_EXCLUDE_LIST'] = \
             $GLOBALS['__PHPUNIT_ISOLATION_BLACKLIST'] = array(realpath({bin_path}));\n"
        );
        hacks = [
            "'phpvfscomposer://'.",
            r"
                $data = str_replace('__DIR__', var_export(dirname($this->realpath), true), $data);
                $data = str_replace('__FILE__', var_export($this->realpath, true), $data);",
        ];
    }
    let (mut hint, mut stream) = ("", String::new());
    if !interpreter.is_empty() {
        hint = " using a stream wrapper to prevent the shebang from being output on PHP<8\n *";
        stream = fill(
            STREAM_PROXY,
            &[
                ("BIN_PATH_EXPORTED", &bin_path),
                ("PHPUNIT_HACK1", hacks[0]),
                ("PHPUNIT_HACK2", hacks[1]),
            ],
        );
    }
    let interpreter = if interpreter.is_empty() {
        "#!/usr/bin/env php"
    } else {
        str::from_utf8(interpreter).ok()?.trim_ascii()
    };
    let text = fill(
        PHP_PROXY,
        &[
            ("BIN_PATH", &format!("../{path}")),
            ("BIN_PATH_EXPORTED", &bin_path),
            ("GLOBALS_CODE", &globals),
            ("STREAM_HINT", hint),
            ("STREAM_PROXY_CODE", &stream),
        ],
    );
    Some(format!("{interpreter}\n{text}"))
}

fn shell(path: &str, composer: [u32; 3]) -> String {
    let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
    let directory = format!("'../{}'", directory.replace('\'', r"'\''"));
    let mut template = SHELL_PROXY.to_owned();
    if composer < [2, 8, 2] {
        template = template.replace("\nexec \"${dir}", "\n\"${dir}");
    }
    if composer >= [2, 8, 12] {
        template = template.replace("realpath $selfArg", "realpath \"$selfArg\"");
    }
    fill(&template, &[("BIN_DIR", &directory), ("BIN_FILE", file)])
}
