//! The `Link` header, by the grammar of RFC 8288 section 3, with the lists,
//! white space and quoted strings of RFC 9110 section 5.6.

/// The link that Nix records: the last header, one per line, in the exact form
/// `<URL>; rel="immutable"`. Nix ignores one with other links or parameters.
pub(super) fn recorded(headers: &str) -> Option<&str> {
    headers.lines().rev().find_map(|header| {
        let (url, relation) = header.trim().strip_prefix('<')?.split_once('>')?;
        relation
            .eq_ignore_ascii_case("; rel=\"immutable\"")
            .then_some(url)
    })
}

/// The targets of the links in one header that have the relation `immutable`. A
/// header that does not follow the grammar has none.
pub(super) fn immutable(header: &str) -> Vec<&str> {
    parse(&mut Reader(header)).unwrap_or_default()
}

fn parse<'a>(header: &mut Reader<'a>) -> Option<Vec<&'a str>> {
    let mut targets = Vec::new();
    loop {
        header.space();
        // A list can have empty elements.
        if header.next('<') {
            let target = header.take(|c| !c.is_whitespace() && !"<>\"".contains(c));
            if !header.next('>') {
                return None;
            }
            // Only the first relation parameter counts.
            let mut relation = None;
            while header.parameter_follows() {
                if let Some((name, value)) = header.parameter()?
                    && name.eq_ignore_ascii_case("rel")
                {
                    relation.get_or_insert(value);
                }
            }
            let relation = relation.unwrap_or_default();
            if relation
                .split(' ')
                .any(|name| name.eq_ignore_ascii_case("immutable"))
            {
                targets.push(target);
            }
        }
        if header.0.is_empty() {
            return Some(targets);
        }
        if !header.next(',') {
            return None;
        }
    }
}

struct Reader<'a>(&'a str);

impl<'a> Reader<'a> {
    fn next(&mut self, expected: char) -> bool {
        let rest = self.0.strip_prefix(expected);
        self.0 = rest.unwrap_or(self.0);
        rest.is_some()
    }

    fn take(&mut self, wanted: impl Fn(char) -> bool) -> &'a str {
        let end = self.0.find(|c| !wanted(c)).unwrap_or(self.0.len());
        let (taken, rest) = self.0.split_at(end);
        self.0 = rest;
        taken
    }

    fn space(&mut self) {
        self.take(|c| c == ' ' || c == '\t');
    }

    fn parameter_follows(&mut self) -> bool {
        self.space();
        let follows = self.next(';');
        self.space();
        follows
    }

    // `name`, `name=token` or `name="text"`. There may be nothing after a semicolon.
    // The outer `None` is an error.
    fn parameter(&mut self) -> Option<Option<(&'a str, String)>> {
        let name = self.take(is_token);
        if name.is_empty() {
            return (self.0.is_empty() || self.0.starts_with([';', ','])).then_some(None);
        }
        self.space();
        if !self.next('=') {
            return Some(Some((name, String::new())));
        }
        self.space();
        let value = if self.next('"') {
            self.quoted()?
        } else {
            let value = self.take(is_token);
            (!value.is_empty()).then(|| value.to_owned())?
        };
        Some(Some((name, value)))
    }

    // The rest of a quoted string. A backslash quotes the next character.
    fn quoted(&mut self) -> Option<String> {
        let mut text = String::new();
        let mut chars = self.0.chars();
        loop {
            let c = match chars.next()? {
                '"' => break,
                '\\' => chars.next()?,
                c => c,
            };
            if c.is_ascii_control() && c != '\t' {
                return None;
            }
            text.push(c);
        }
        self.0 = chars.as_str();
        Some(text)
    }
}

fn is_token(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

#[cfg(test)]
mod tests {
    use super::immutable;

    #[test]
    fn the_relation_of_a_link_is_read_by_the_grammar() {
        for (header, targets) in [
            (r#"<a>; rel="immutable""#, &["a"][..]),
            ("<a>; rel=immutable", &["a"]),
            ("<a>;REL=Immutable", &["a"]),
            ("<a> ; rel = immutable ;", &["a"]),
            ("<a>\t;\trel\t=\t\"immutable\"\t", &["a"]),
            (r#"<a>; rel="next immutable""#, &["a"]),
            (r#"<a>; rel="im\mutable""#, &["a"]),
            (r#"<a>; title="a\"b"; rel="immutable""#, &["a"]),
            (r#"<a>; title="a\\"; rel="immutable""#, &["a"]),
            (r#"<a>; title=",;<b>"; rel=immutable"#, &["a"]),
            ("<a>; title=\"\u{e9}\"; rel=immutable", &["a"]),
            ("<a>; x; ; y=1; rel=immutable", &["a"]),
            ("<a,b;c>; rel=immutable", &["a,b;c"]),
            ("<>; rel=immutable", &[""]),
            (r#"<a>; rel=next, <b>; rel="immutable""#, &["b"]),
            ("<a>; rel=immutable,<b>;rel=immutable", &["a", "b"]),
            (" , ,<a>; rel=immutable, ,", &["a"]),
            // Other links.
            ("", &[]),
            ("<a>", &[]),
            ("<a>; rel", &[]),
            ("<a>; rel=next; rel=immutable", &[]),
            ("<a>; rel=immutable2", &[]),
            ("<a>; rel*=immutable", &[]),
            ("<a>; rev=immutable", &[]),
            (r#"<a>; title="rel=immutable""#, &[]),
            (r#"<a>; title="\"; rel=immutable""#, &[]),
            (r#"<a>; title="x, <b>; rel=immutable""#, &[]),
            // No header by the grammar.
            ("a; rel=immutable", &[]),
            ("<a; rel=immutable", &[]),
            ("<a> rel=immutable", &[]),
            ("<a>; rel=", &[]),
            ("<a>; rel=immutable x", &[]),
            ("<a b>; rel=immutable", &[]),
            ("<a>; rel=immutable <b>; rel=immutable", &[]),
            (r#"<a>; rel="immutable"#, &[]),
            (r#"<a>; rel="immutable\"#, &[]),
            (r#"<a>; rel="immutable\""#, &[]),
            (r#"<a>; =x; rel=immutable"#, &[]),
        ] {
            assert_eq!(immutable(header), targets, "{header}");
        }
    }

    // A small generator, so that a failure can be repeated.
    struct Numbers(u64);

    impl Numbers {
        fn below(&mut self, end: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % end as u64).unwrap()
        }

        fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }
    }

    #[test]
    fn generated_headers_have_the_links_that_were_put_in() {
        const PIECES: [&str; 20] = [
            "<",
            ">",
            "\"",
            "\\",
            ";",
            ",",
            "=",
            " ",
            "\t",
            "rel",
            "immutable",
            "next",
            "a",
            "<b>",
            "; rel=immutable",
            "rel=\"",
            "\u{e9}",
            "\n",
            "\u{0}",
            "*",
        ];
        let numbers = &mut Numbers(0x9e37_79b9_7f4a_7c15);
        for _ in 0..20_000 {
            let mut header = String::new();
            let mut expected = Vec::new();
            for link in 0..numbers.below(4) {
                if link > 0 {
                    header += numbers.one(&[",", " , ", ",, ", ",\t"]);
                }
                let target = format!("https://a.org/{link}?x=1,2;3");
                header += &format!("<{target}>");
                let mut relation = None;
                for _ in 0..numbers.below(5) {
                    header += numbers.one(&[";", " ; ", "; ", ";;", "\t;"]);
                    let name = numbers.one(&["rel", "Rel", "title", "x"]);
                    let plain = numbers.one(&["immutable", "IMMUTABLE", "next", "mutable"]);
                    let mut value = plain.to_owned();
                    header += name;
                    header += numbers.one(&["=", " =", "= "]);
                    if numbers.below(2) == 0 {
                        header += plain;
                    } else {
                        if numbers.below(2) == 0 {
                            value.push(' ');
                            // Any text can be quoted.
                            for _ in 0..numbers.below(6) {
                                value += numbers.one(&PIECES[..17]);
                            }
                        }
                        header.push('"');
                        for c in value.chars() {
                            if matches!(c, '"' | '\\') || numbers.below(9) == 0 {
                                header.push('\\');
                            }
                            header.push(c);
                        }
                        header.push('"');
                    }
                    if name.eq_ignore_ascii_case("rel") {
                        relation.get_or_insert(value);
                    }
                }
                if relation.is_some_and(|names| {
                    names
                        .split(' ')
                        .any(|name| name.eq_ignore_ascii_case("immutable"))
                }) {
                    expected.push(target);
                }
            }
            assert_eq!(immutable(&header), expected, "{header}");
            // Neither does arbitrary text stop it.
            let text: String = (0..numbers.below(30))
                .map(|_| numbers.one(&PIECES))
                .collect();
            immutable(&text);
            let mut end = numbers.below(header.len() + 1);
            while !header.is_char_boundary(end) {
                end -= 1;
            }
            immutable(&header[..end]);
        }
    }
}
