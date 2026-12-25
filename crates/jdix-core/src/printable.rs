//! Text from a flake, a lock or a server, made safe to print.

/// `text` with control characters and text direction marks as escapes, so that
/// they cannot change what a terminal shows. Escaping the result again changes nothing.
pub fn printable_text(text: &str) -> String {
    escape(text, |_, _| false)
}

/// As [printable_text], but line breaks and tabs stay, for text that is meant to have
/// several lines.
pub fn printable_lines(text: &str) -> String {
    escape(text, |c, next| {
        matches!(c, '\n' | '\t') || (c == '\r' && next == Some('\n'))
    })
}

// `keep` gets each unprintable character and the one after it.
fn escape(text: &str, keep: impl Fn(char, Option<char>) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if is_unprintable(c) && !keep(c, chars.peek().copied()) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether [printable_text] escapes `c`.
pub fn is_unprintable(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// `text` as one quoted word of a command to copy, safe to print and read the same by
/// Bash, zsh and fish. The usual form is `"text"`, as Nix prints it. Only a directory's
/// name may end with a line break: it gets a `/` after it, or the shell would drop it.
pub fn shell_quoted(text: &str) -> String {
    let octal = |c: char| matches!(c, '\'' | '\\' | '!') || is_unprintable(c);
    // fish reads a backslash in single quotes in another way.
    if text.contains(|c| c == '\\' || is_unprintable(c)) {
        let mut word = String::from("\"$(printf '");
        for (at, c) in text.char_indices() {
            match c {
                '%' => word += "%%",
                // Not an option of printf.
                c if octal(c) || (at == 0 && c == '-') => {
                    for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                        word += &format!("\\{byte:03o}");
                    }
                }
                c => word.push(c),
            }
        }
        if text.ends_with('\n') {
            word.push('/');
        }
        word + "')\""
    } else if text.contains(['"', '$', '`', '!']) {
        format!("'{}'", text.replace('\'', "'\\''"))
    } else {
        format!("\"{text}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_terminal_acts_on_is_escaped() {
        let ordinary = "é “x” 日本 \\ '\"";
        assert_eq!(printable_text(ordinary), ordinary);
        let text = "a\tb\r\nc\rd\u{1b}[2J\u{202e}";
        let line = r"a\u{9}b\u{d}\u{a}c\u{d}d\u{1b}[2J\u{202e}";
        assert_eq!(printable_text(text), line);
        assert_eq!(printable_text(line), line);
        let lines = "a\tb\r\nc\\u{d}d\\u{1b}[2J\\u{202e}";
        assert_eq!(printable_lines(text), lines);
        assert_eq!(printable_lines(lines), lines);
    }

    #[test]
    fn a_shell_reads_a_quoted_word_back() {
        assert_eq!(shell_quoted("dir/é it's.nix"), "\"dir/é it's.nix\"");
        assert_eq!(shell_quoted("$(a) 'b'"), r"'$(a) '\''b'\'''");
        assert_eq!(shell_quoted("/a\n"), r#""$(printf '/a\012/')""#);
        for text in [
            "a b",
            "it's",
            "-n",
            "a\"b",
            "$HOME",
            "$(echo x)",
            "`echo x`",
            "a!b 'c'",
            r"a\b\\c\'d",
            "-n%s\u{1b}[2J\nb\t\u{202e}é!'\"$HOME`",
        ] {
            let word = shell_quoted(text);
            assert!(!word.contains(is_unprintable), "{word:?}");
            assert_eq!(printable_text(&word), word);
            #[cfg(target_os = "linux")]
            for shell in ["bash", "zsh", "fish"] {
                // Not every machine has all of them.
                if let Ok(output) = std::process::Command::new(shell)
                    .args(["-c", &format!("printf %s {word}")])
                    .output()
                {
                    assert_eq!(output.stdout, text.as_bytes(), "{shell}: {word}");
                }
            }
        }
    }

    // Messages that quote a name with `{:?}` need no other escape.
    #[test]
    fn debug_escapes_all_of_it() {
        for c in ('\0'..=char::MAX).filter(|c| is_unprintable(*c)) {
            assert!(!format!("{:?}", c.to_string()).contains(c), "{c:?}");
        }
    }
}
