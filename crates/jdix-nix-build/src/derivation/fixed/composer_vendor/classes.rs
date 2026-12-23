//! The classes that a PHP file declares, as Composer's class map generator sees
//! them.
//!
//! Composer does not parse PHP. It removes comments, strings and what is outside
//! of `<?php`, then looks for `class Name`. The same two steps are here, since
//! what they miss or add is part of the output.

use std::ops::Range;

/// The syntax that depends on the version of PHP that Composer runs on.
#[derive(Clone, Copy, Debug)]
pub(super) struct Syntax {
    /// `#[` starts an attribute and not a comment. Since PHP 8.0.
    pub(super) attributes: bool,
    /// `enum` declares a type. Since PHP 8.1.
    pub(super) enums: bool,
    /// Whether `\class` cannot be a declaration. Since Composer 2.7.8.
    pub(super) checks_backslash: bool,
}

/// What a class takes in memory and in the class map besides its name.
pub(super) const CLASS: usize = 64;
/// Strings and code in each other. More than a few are unusual.
const MAX_NESTED: usize = 10_000;

const TYPES: [&[u8]; 4] = [b"class", b"interface", b"trait", b"enum"];

impl Syntax {
    fn types(self) -> &'static [&'static [u8]] {
        if self.enums { &TYPES } else { &TYPES[..3] }
    }

    /// The names of the classes in `text`, with their namespaces. Each name and
    /// [`CLASS`] are taken from the bytes that are `left`. The error is the reason
    /// why the file is unsupported.
    pub(super) fn classes(
        self,
        text: &[u8],
        left: &mut usize,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        let text = self.strip(text)?;
        let declarations = self.count(&text);
        if declarations == 0 {
            return Ok(Vec::new());
        }
        self.find(&self.clean(&text, declarations == 1), left)
            .ok_or("the class map exceeds 64 MiB")
    }

    /// `php_strip_whitespace`: drop comments, and make each whitespace a space.
    fn strip(self, text: &[u8]) -> Result<Vec<u8>, &'static str> {
        enum Mode {
            /// Between `<?php` and `?>`.
            Script,
            /// In `{$…}` of a string, with the number of open braces.
            Nested(usize),
            /// In a string or a command with variables.
            Quoted(u8),
        }
        let mut out = Vec::with_capacity(text.len());
        let mut modes = Vec::new();
        let mut at = 0;
        while at < text.len() {
            if modes.len() > MAX_NESTED {
                return Err("a PHP file has more than 10,000 strings in each other");
            }
            let rest = &text[at..];
            let Some(mode) = modes.last_mut() else {
                let end = memchr::memmem::find(rest, b"<?").map_or(rest.len(), |start| start + 2);
                out.extend_from_slice(&rest[..end]);
                at += end;
                modes.push(Mode::Script);
                continue;
            };
            let mut copy = 1;
            if let Mode::Quoted(quote) = mode {
                if rest[0] == b'\\' {
                    copy = rest.len().min(2);
                } else if rest[0] == *quote {
                    modes.pop();
                } else if rest.starts_with(b"{$") {
                    modes.push(Mode::Nested(1));
                } else if rest.starts_with(b"${") {
                    copy = 2;
                    modes.push(Mode::Nested(1));
                }
                out.extend_from_slice(&rest[..copy]);
                at += copy;
                continue;
            }
            match rest[0] {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    let blank = |b: &u8| matches!(b, b' ' | b'\t' | b'\r' | b'\n');
                    at += rest.iter().take_while(|b| blank(b)).count();
                    out.push(b' ');
                    continue;
                }
                b'#' if !(self.attributes && rest.starts_with(b"#[")) => {
                    at += line_comment(rest);
                    continue;
                }
                b'/' if rest.starts_with(b"//") => {
                    at += line_comment(rest);
                    continue;
                }
                b'/' if rest.starts_with(b"/*") => {
                    let end = memchr::memmem::find(&rest[2..], b"*/");
                    at += end.map_or(rest.len(), |end| end + 4);
                    continue;
                }
                b'?' if rest.starts_with(b"?>") => {
                    copy = 2;
                    modes.clear();
                }
                b'\'' => copy = quoted(rest),
                quote @ (b'"' | b'`') => modes.push(Mode::Quoted(quote)),
                b'<' => {
                    if let Some((start, label)) = heredoc(rest) {
                        copy = start + heredoc_end(&rest[start..], &rest[label]);
                    }
                }
                b'{' => {
                    if let Mode::Nested(depth) = mode {
                        *depth += 1;
                    }
                }
                b'}' => {
                    if let Mode::Nested(depth) = mode {
                        *depth -= 1;
                        if *depth == 0 {
                            modes.pop();
                        }
                    }
                }
                _ => {}
            }
            out.extend_from_slice(&rest[..copy]);
            at += copy;
        }
        Ok(out)
    }

    /// How many declarations there could be.
    fn count(self, text: &[u8]) -> usize {
        words(text)
            .filter(|word| {
                text.get(word.end).copied().is_some_and(is_space)
                    && self.type_of(&text[word.clone()]).is_some()
            })
            .count()
    }

    fn type_of(self, word: &[u8]) -> Option<&'static [u8]> {
        let mut types = self.types().iter();
        types.find(|name| word.eq_ignore_ascii_case(name)).copied()
    }

    /// Replace strings with `null` and drop what is outside of `<?` and `?>`. If
    /// there is a `single` declaration then stop after it.
    fn clean(self, text: &[u8], single: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        let mut at = 0;
        'php: while at < text.len() {
            let start = memchr::memmem::find(&text[at..], b"<?");
            at = start.map_or(text.len(), |start| at + start + 2);
            out.extend_from_slice(b"<?");
            while at < text.len() {
                let rest = &text[at..];
                let string = match rest[0] {
                    b'?' if rest.starts_with(b"?>") => {
                        out.extend_from_slice(b"?>");
                        at += 2;
                        continue 'php;
                    }
                    b'"' | b'\'' => Some(quoted(rest)),
                    b'<' => heredoc(rest)
                        .map(|(start, label)| start + heredoc_end(&rest[start..], &rest[label])),
                    b'/' if rest.starts_with(b"//") => {
                        let end = memchr::memchr2(b'\r', b'\n', rest);
                        at += end.unwrap_or(rest.len());
                        continue;
                    }
                    b'/' if rest.starts_with(b"/*") => {
                        let end = memchr::memmem::find(&rest[2..], b"*/");
                        at += end.map_or(rest.len(), |end| end + 4);
                        continue;
                    }
                    _ => None,
                };
                if let Some(len) = string {
                    out.extend_from_slice(b"null");
                    at += len;
                    continue;
                }
                // The start of a word first, to measure each word only once.
                if single
                    && !is_word(text[at - 1])
                    && self.types().contains(&&rest[..end_of(rest, 0, is_word)])
                    && !matches!(text[at - 1], b'$' | b':' | b'>')
                    && let Some((_, end)) = declaration(text, at)
                {
                    out.extend_from_slice(&text[at - 1..end]);
                    return out;
                }
                out.push(rest[0]);
                at += 1;
            }
        }
        out
    }

    /// The classes in cleaned `text`. Nothing if they need more than what is `left`.
    /// A long namespace is in the name of each class, so a small file can have
    /// names of any size: they count before they are copied.
    fn find(self, text: &[u8], left: &mut usize) -> Option<Vec<Vec<u8>>> {
        let mut classes = Vec::new();
        let mut namespace = Vec::new();
        let mut next = 0;
        for word in words(text) {
            let before = word.start.checked_sub(1).map(|at| text[at]);
            if word.start < next
                || matches!(before, Some(b'$' | b':' | b'>'))
                || (self.checks_backslash && before == Some(b'\\'))
            {
                continue;
            }
            let keyword = &text[word.clone()];
            if keyword.eq_ignore_ascii_case(b"namespace") {
                if let Some((name, end)) = namespace_of(text, word.end) {
                    namespace = name;
                    // Names have no backslash at their start.
                    if !namespace.is_empty() {
                        namespace.push(b'\\');
                    }
                    next = end;
                }
                continue;
            }
            let Some(kind) = self.type_of(keyword) else {
                continue;
            };
            let Some((name, end)) = declaration(text, word.start) else {
                continue;
            };
            next = end;
            let mut name = &text[name];
            // An anonymous class.
            if name == b"extends" || name == b"implements" {
                continue;
            }
            // XHP, an extension of the syntax.
            let xhp = name[0] == b':';
            let mut len = namespace.len() + name.len();
            if xhp {
                // `xhp_` for the first colon, and `__` for each other one.
                len += 3 + name[1..].iter().filter(|b| **b == b':').count();
            } else if kind == b"enum"
                && let Some(colon) = name.iter().rposition(|b| *b == b':')
            {
                // The type after an enum's name.
                len -= name.len() - colon;
                name = &name[..colon];
            }
            *left = left.checked_sub(len + CLASS)?;
            let mut class = Vec::with_capacity(len);
            class.extend_from_slice(&namespace);
            if xhp {
                class.extend_from_slice(b"xhp_");
                for b in &name[1..] {
                    match b {
                        b'-' => class.push(b'_'),
                        b':' => class.extend_from_slice(b"__"),
                        b => class.push(*b),
                    }
                }
            } else {
                class.extend_from_slice(name);
            }
            debug_assert_eq!(class.len(), len);
            classes.push(class);
        }
        Some(classes)
    }
}

/// `\w`.
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `\s`.
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

/// What PHP allows at the start of a name.
fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x7f
}

fn is_name(b: u8) -> bool {
    is_name_start(b) || b.is_ascii_digit()
}

/// The runs of word characters in `text`.
fn words(text: &[u8]) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let start = at + text[at..].iter().position(|b| is_word(*b))?;
        at = end_of(text, start, is_word);
        Some(start..at)
    })
}

/// Where the run of bytes from `start` that are `like` this ends.
fn end_of(text: &[u8], start: usize, like: impl Fn(u8) -> bool) -> usize {
    let run = text[start..].iter().take_while(|b| like(**b));
    start + run.count()
}

/// The length of the comment at the start of `rest`, without the end of its line.
fn line_comment(rest: &[u8]) -> usize {
    let mut from = 0;
    while let Some(end) = memchr::memchr3(b'\r', b'\n', b'?', &rest[from..]) {
        let end = from + end;
        if rest[end] != b'?' || rest[end..].starts_with(b"?>") {
            return end;
        }
        from = end + 1;
    }
    rest.len()
}

/// The length of the string without variables at the start of `rest`.
fn quoted(rest: &[u8]) -> usize {
    let mut at = 1;
    while let Some(end) = memchr::memchr2(b'\\', rest[0], &rest[at..]) {
        at += end + 1;
        if rest[at - 1] == rest[0] {
            return at;
        }
        // Only these two can be escaped.
        if rest.get(at).is_some_and(|b| *b == b'\\' || *b == rest[0]) {
            at += 1;
        }
    }
    rest.len()
}

/// The length of a heredoc's or nowdoc's first line at the start of `rest`, and
/// its label.
fn heredoc(rest: &[u8]) -> Option<(usize, Range<usize>)> {
    if !rest.starts_with(b"<<<") {
        return None;
    }
    let mut start = end_of(rest, 3, |b| b == b' ' || b == b'\t');
    let quote = rest.get(start).filter(|b| matches!(b, b'"' | b'\''));
    start += usize::from(quote.is_some());
    rest.get(start).filter(|b| is_name_start(**b))?;
    let label = start..end_of(rest, start, is_name);
    let mut end = label.end;
    if let Some(quote) = quote {
        rest.get(end).filter(|b| *b == quote)?;
        end += 1;
    }
    match &rest[end..] {
        [b'\r', b'\n', ..] => Some((end + 2, label)),
        [b'\r' | b'\n', ..] => Some((end + 1, label)),
        _ => None,
    }
}

/// The length of a heredoc after its first line, up to the end of its last label.
fn heredoc_end(rest: &[u8], label: &[u8]) -> usize {
    let mut at = 0;
    while at < rest.len() {
        at = end_of(rest, at, |b| b == b' ' || b == b'\t');
        if let Some(after) = rest[at..].strip_prefix(label)
            && !after.first().copied().is_some_and(is_name)
        {
            return at + label.len();
        }
        let Some(end) = memchr::memchr2(b'\r', b'\n', &rest[at..]) else {
            break;
        };
        at = end_of(rest, at + end, |b| b == b'\r' || b == b'\n');
    }
    rest.len()
}

/// The name after the keyword at `start`, and the end of both.
fn declaration(text: &[u8], start: usize) -> Option<(Range<usize>, usize)> {
    let keyword = end_of(text, start, is_word);
    let name = end_of(text, keyword, is_space);
    if name == keyword {
        return None;
    }
    text.get(name)
        .filter(|b| is_name_start(**b) || **b == b':')?;
    let end = end_of(text, name, |b| is_name(b) || b == b':' || b == b'-');
    Some((name..end, end))
}

/// The namespace after the keyword that ends at `at`, and the end of both.
fn namespace_of(text: &[u8], at: usize) -> Option<(Vec<u8>, usize)> {
    let part = |at: usize| {
        let start = end_of(text, at, is_space);
        let end = end_of(text, start, is_name);
        let starts = text.get(start).copied().is_some_and(is_name_start);
        starts.then_some((start, end))
    };
    let mut name = Vec::new();
    let mut end = at;
    if let Some((start, next)) = part(at).filter(|(start, _)| *start > at) {
        name.extend_from_slice(&text[start..next]);
        end = next;
        loop {
            let slash = end_of(text, end, is_space);
            if text.get(slash) != Some(&b'\\') {
                break;
            }
            let Some((start, next)) = part(slash + 1) else {
                break;
            };
            name.push(b'\\');
            name.extend_from_slice(&text[start..next]);
            end = next;
        }
    }
    let end = end_of(text, end, is_space);
    matches!(text.get(end), Some(b'{' | b';')).then_some((name, end + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHP8: Syntax = Syntax {
        attributes: true,
        enums: true,
        checks_backslash: true,
    };

    fn classes(syntax: Syntax, text: &str) -> Vec<String> {
        let classes = syntax.classes(text.as_bytes(), &mut usize::MAX.clone());
        let text = classes.unwrap().into_iter().map(String::from_utf8);
        text.collect::<Result<_, _>>().unwrap()
    }

    #[test]
    fn finds_declarations() {
        for (text, expected) in [
            ("", &[][..]),
            ("class Html {}", &[]),
            ("<?php class One {}", &["One"]),
            (
                "<?php\nnamespace A\\B;\nfinal class C extends D {}\ninterface E {}\n",
                &["A\\B\\C", "A\\B\\E"],
            ),
            (
                "<?php namespace A { class B {} } namespace { trait C {} }",
                &["A\\B", "C"],
            ),
            (
                "<?php namespace  A \\ B ; class C {} class D {}",
                &["A\\B\\C", "A\\B\\D"],
            ),
            // Neither a constant nor a variable or an anonymous class.
            (
                "<?php class A {} $a = B::class ; $class = new class extends C {}; $x->class ;",
                &["A"],
            ),
            // Comments and strings.
            (
                "<?php // class A {}\n# it's class B {}\n/* class C {} */ class D { const E = 'class F {}'; }",
                &["D"],
            ),
            (
                "<?php $a = \"{$b[\"class C \"]} class D \"; class E {} class F {}",
                &["E", "F"],
            ),
            (
                "<?php $a = <<<'EOT'\n class A {}\n EOTX\n  EOT; class B {} class C {}",
                &["B", "C"],
            ),
            (
                "<?php // class A ?> class B <?php class C {} class D {}",
                &["C", "D"],
            ),
            // Composer does not see this one.
            ("<?php class/**/A {}", &[]),
            ("<?php CLASS A {} Interface B {}", &["A", "B"]),
            (
                "<?php #[A] enum B: string { case C = 'c'; } enum D:int {}",
                &["B", "D"],
            ),
            ("<?php class :a:b-c {} class D {}", &["xhp_a__b_c", "D"]),
            // The first declaration of a kind that Composer takes for the only one.
            ("<?php /* class */ class A {}", &["A"]),
        ] {
            assert_eq!(classes(PHP8, text), expected, "{text}");
        }
    }

    #[test]
    fn keeps_names_that_are_not_text() {
        let text = b"<?php namespace \xff; class \xa9 {} class A {}";
        let classes = PHP8.classes(text, &mut 1000).unwrap();
        assert_eq!(classes, [&b"\xff\\\xa9"[..], b"\xff\\A"]);
    }

    #[test]
    fn follows_the_version_of_php() {
        let php7 = Syntax {
            attributes: false,
            enums: false,
            checks_backslash: false,
        };
        let text = "<?php\n#[A] class B {}\nenum C {}\nclass D {}";
        assert_eq!(classes(PHP8, text), ["B", "C", "D"]);
        assert_eq!(classes(php7, text), ["D"]);
        let text = "<?php class A {} echo \\class B ;";
        assert_eq!(classes(PHP8, text), ["A"]);
        assert_eq!(classes(php7, text), ["A", "B"]);
    }

    /// Measuring the rest of the word at each byte would take hours.
    #[test]
    fn reads_long_words_once() {
        let text = format!("<?php $a = {}; class A {{}}", "a".repeat(8 << 20));
        assert_eq!(classes(PHP8, &text), ["A"]);
    }

    /// Each name is a copy of the namespace. So names count one by one, and not
    /// when all of them are there.
    #[test]
    fn counts_names_before_they_are_copied() {
        let text = format!(
            "<?php namespace {}; {}",
            "N".repeat(1000),
            "class A ".repeat(500)
        );
        let size = 1000 + r"\A".len() + CLASS;
        for (spare, fits) in [(0, true), (7, true), (-1, false)] {
            let mut left = (500 * size).strict_add_signed(spare);
            let found = PHP8.classes(text.as_bytes(), &mut left);
            assert_eq!(found.is_ok(), fits);
            assert_eq!(left, (size.strict_add_signed(spare)) % size);
        }
        let mut left = 3 * size + 5;
        let error = PHP8.classes(text.as_bytes(), &mut left).unwrap_err();
        assert_eq!((error, left), ("the class map exceeds 64 MiB", 5));

        // Only what is in the name counts.
        for (text, name) in [
            ("namespace { class A ", "A"),
            ("class :a:b-c ", "xhp_a__b_c"),
            ("enum A:int ", "A"),
        ] {
            let mut left = 1000;
            let classes = PHP8.classes(format!("<?php {text}").as_bytes(), &mut left);
            assert_eq!(classes.unwrap(), [name.as_bytes()]);
            assert_eq!(left, 1000 - CLASS - name.len());
        }
    }

    #[test]
    fn limits_strings_in_each_other() {
        // Each has a string and the code in it, besides the script.
        let classes = |count: usize| {
            let text = format!("<?php class A {{}} {}", "\"{$".repeat(count));
            PHP8.classes(text.as_bytes(), &mut 1000)
        };
        assert_eq!(classes(MAX_NESTED / 2 - 1).unwrap(), [b"A"]);
        let error = classes(MAX_NESTED / 2 + 1).unwrap_err();
        assert!(error.contains("strings in each other"), "{error}");
    }

    #[test]
    fn stops_at_the_end_of_broken_files() {
        for text in [
            "<?php class A {} class B {} /*",
            "<?php class A {} class B {} //",
            "<?php class A {} class B {} '\\",
            "<?php class A {} class B {} \"{$",
            "<?php class A {} class B {} <<<A\n",
            "<?php class A {} class B {} namespace",
            "<?php class A {} class B {} class ",
        ] {
            assert_eq!(classes(PHP8, text), ["A", "B"], "{text}");
        }
    }
}
