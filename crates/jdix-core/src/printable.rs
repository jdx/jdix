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

    // Messages that quote a name with `{:?}` need no other escape.
    #[test]
    fn debug_escapes_all_of_it() {
        for c in ('\0'..=char::MAX).filter(|c| is_unprintable(*c)) {
            assert!(!format!("{:?}", c.to_string()).contains(c), "{c:?}");
        }
    }
}
