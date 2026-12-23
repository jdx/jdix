//! Parse `.gitattributes` files and apply `eol=crlf` checkout line-ending
//! conversion for native `fetchgit` checkouts.

use super::{too_large, unsupported};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// Maximum size of a single `.gitattributes` blob.
const MAX_GITATTRIBUTES_BYTES: usize = 1 << 20;
/// Maximum number of active `.gitattributes` rules across ancestor directories.
const MAX_GITATTRIBUTES_RULES: usize = 16_384;
/// Maximum number of top-level `[attr]` macro definitions.
const MAX_GITATTRIBUTES_MACROS: usize = 256;
/// Most steps that attributes may take in one checkout, with its submodules. One
/// step is a byte of a path, a rule or attribute that is looked at, or a place in
/// a path that a part of a glob is compared with.
const MAX_STEPS: u64 = 1 << 33;
/// How many steps it takes to parse one byte of a `.gitattributes` file.
const PARSE_STEPS: usize = 8;
/// Number of leading bytes inspected for NUL when `text=auto` is in effect.
const BINARY_SNIFF_BYTES: usize = 8000;

/// What is left of [MAX_STEPS] in a checkout.
pub(super) struct Steps(u64);

impl Default for Steps {
    fn default() -> Self {
        Self(MAX_STEPS)
    }
}

impl Steps {
    /// Count work before it is done.
    fn take(&mut self, steps: usize) -> io::Result<()> {
        self.0 = self
            .0
            .checked_sub(steps as u64)
            .ok_or_else(|| unsupported(".gitattributes takes too long for this many files"))?;
        Ok(())
    }
}

/// Effective checkout line-ending conversion for a regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CheckoutEol {
    /// Leave blob bytes unchanged.
    Raw,
    /// Convert standalone LF (`\n`) to CRLF (`\r\n`) unconditionally.
    Crlf,
    /// Convert standalone LF (`\n`) to CRLF (`\r\n`) unless the blob looks
    /// binary or already contains CRLF.
    AutoCrlf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextAttr {
    Unspecified,
    Set,
    Unset,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EolAttr {
    Crlf,
    Lf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(u8),
    AnyNonSlash,
    StarNonSlash,
    AnyPath,
    LeadingDoubleStarSlash,
    SlashDoubleStarSlash,
    /// One bit for each byte that it matches. A slash is never one of them.
    Class(Box<[u64; 4]>),
}

#[derive(Debug, Clone)]
enum Pattern {
    ExactBasename(Vec<u8>),
    ExactPath(Vec<u8>),
    GlobBasename(Vec<Token>),
    GlobPath(Vec<Token>),
}

impl Pattern {
    /// Whether it matches the path `rel_path`, whose last component is
    /// `basename`.
    fn matches(&self, rel_path: &[u8], basename: &[u8], steps: &mut Steps) -> io::Result<bool> {
        match self {
            Self::ExactBasename(expected) => equal(expected, basename, steps),
            Self::GlobBasename(tokens) => match_tokens(tokens, basename, steps),
            Self::ExactPath(expected) => equal(expected, rel_path, steps),
            Self::GlobPath(tokens) => match_tokens(tokens, rel_path, steps),
        }
    }
}

fn equal(expected: &[u8], text: &[u8], steps: &mut Steps) -> io::Result<bool> {
    if expected.len() != text.len() {
        return Ok(false);
    }
    // Many bytes are compared at once.
    steps.take(text.len() / 16)?;
    Ok(expected == text)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MacroState {
    Set,
    Unset,
    Unspecified,
}

#[derive(Debug, Clone)]
enum AttrToken {
    Text(TextAttr),
    Eol(Option<EolAttr>),
    Macro(Vec<u8>, MacroState),
}

#[derive(Debug, Clone)]
struct Rule {
    pattern: Pattern,
    tokens: Vec<AttrToken>,
}

struct Frame {
    dir_depth: usize,
    rules: Vec<Rule>,
}

/// Scoped stack of `.gitattributes` files along the current directory path
/// within a single Git repository.
pub(super) struct AttributeStack {
    frames: Vec<Frame>,
    macros: BTreeMap<Vec<u8>, Vec<AttrToken>>,
    total_rules: usize,
}

impl Default for AttributeStack {
    fn default() -> Self {
        let mut macros = BTreeMap::new();
        // Built-in `binary` macro (`-diff -merge -text`).
        macros.insert(b"binary".to_vec(), vec![AttrToken::Text(TextAttr::Unset)]);
        Self {
            frames: Vec::new(),
            macros,
            total_rules: 0,
        }
    }
}

impl AttributeStack {
    /// Parse a `.gitattributes` blob at `dir_depth` and push its rules.
    pub(super) fn push(
        &mut self,
        dir_depth: usize,
        data: &[u8],
        steps: &mut Steps,
    ) -> io::Result<()> {
        if data.len() > MAX_GITATTRIBUTES_BYTES {
            return Err(too_large(".gitattributes exceeds size limit"));
        }
        steps.take(PARSE_STEPS * data.len())?;
        let remaining = MAX_GITATTRIBUTES_RULES.saturating_sub(self.total_rules);
        let allow_macros = dir_depth == 0;
        let rules = parse_gitattributes(data, remaining, allow_macros, &mut self.macros)?;
        self.total_rules += rules.len();
        self.frames.push(Frame { dir_depth, rules });
        Ok(())
    }

    /// Pop the most recently pushed `.gitattributes` frame.
    pub(super) fn pop(&mut self) {
        if let Some(frame) = self.frames.pop() {
            self.total_rules -= frame.rules.len();
        }
    }

    /// Resolve the effective checkout EOL conversion for a regular file at
    /// `path` (repository-relative path components).
    ///
    /// Evaluates matching rules from highest to lowest precedence (deepest
    /// `.gitattributes` to root, bottom to top, right to left), matching Git's
    /// `attr.c` semantics so macros only expand when set and `-macro`/`!macro`
    /// block lower-precedence macro uses without clearing independently set
    /// `text` or `eol` attributes.
    pub(super) fn checkout_eol(
        &self,
        path: &[&[u8]],
        steps: &mut Steps,
    ) -> io::Result<CheckoutEol> {
        let Some(&basename) = path.last().filter(|_| !self.frames.is_empty()) else {
            return Ok(CheckoutEol::Raw);
        };
        steps.take(path.iter().map(|part| part.len() + 1).sum())?;
        let joined = path.join(&b'/');
        // Where the path relative to the directory of a frame starts.
        let mut depth = path.len();
        let mut start = joined.len() + 1;
        let mut text: Option<TextAttr> = None;
        let mut eol: Option<Option<EolAttr>> = None;
        let mut decided_macros: BTreeSet<&[u8]> = BTreeSet::new();

        'outer: for frame in self.frames.iter().rev() {
            if frame.dir_depth >= path.len() {
                continue;
            }
            while depth > frame.dir_depth {
                depth -= 1;
                start -= path[depth].len() + 1;
            }
            let rel_path = &joined[start..];
            for rule in frame.rules.iter().rev() {
                steps.take(1)?;
                if rule.pattern.matches(rel_path, basename, steps)? {
                    for token in rule.tokens.iter().rev() {
                        apply_token(
                            token,
                            &self.macros,
                            &mut text,
                            &mut eol,
                            &mut decided_macros,
                            steps,
                        )?;
                        if text.is_some() && eol.is_some() {
                            break 'outer;
                        }
                    }
                }
            }
        }

        let text = text.unwrap_or(TextAttr::Unspecified);
        let eol = eol.flatten();
        Ok(match (text, eol) {
            (TextAttr::Unset, _) => CheckoutEol::Raw,
            (TextAttr::Auto, Some(EolAttr::Crlf)) => CheckoutEol::AutoCrlf,
            (TextAttr::Set | TextAttr::Unspecified, Some(EolAttr::Crlf)) => CheckoutEol::Crlf,
            _ => CheckoutEol::Raw,
        })
    }
}

fn apply_token<'a>(
    token: &'a AttrToken,
    macros: &'a BTreeMap<Vec<u8>, Vec<AttrToken>>,
    text: &mut Option<TextAttr>,
    eol: &mut Option<Option<EolAttr>>,
    decided_macros: &mut BTreeSet<&'a [u8]>,
    steps: &mut Steps,
) -> io::Result<()> {
    steps.take(1)?;
    match token {
        AttrToken::Text(t) => {
            if text.is_none() {
                *text = Some(*t);
            }
        }
        AttrToken::Eol(e) => {
            if eol.is_none() {
                *eol = Some(*e);
            }
        }
        AttrToken::Macro(name, state) => {
            steps.take(name.len())?;
            if !decided_macros.insert(name.as_slice()) {
                return Ok(());
            }
            if *state == MacroState::Set
                && let Some(body) = macros.get(name.as_slice())
            {
                for sub in body.iter().rev() {
                    apply_token(sub, macros, text, eol, decided_macros, steps)?;
                    if text.is_some() && eol.is_some() {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Apply `mode` to a regular file's blob contents, failing closed if the
/// converted output would exceed `max_bytes`.
pub(super) fn apply_eol<'a>(
    contents: &'a [u8],
    mode: CheckoutEol,
    max_bytes: usize,
) -> io::Result<Cow<'a, [u8]>> {
    match mode {
        CheckoutEol::Raw => Ok(Cow::Borrowed(contents)),
        CheckoutEol::AutoCrlf => {
            let sniff = &contents[..contents.len().min(BINARY_SNIFF_BYTES)];
            if sniff.contains(&0) {
                return Ok(Cow::Borrowed(contents));
            }
            if contents.windows(2).any(|w| w == b"\r\n") {
                return Ok(Cow::Borrowed(contents));
            }
            lf_to_crlf(contents, max_bytes)
        }
        CheckoutEol::Crlf => lf_to_crlf(contents, max_bytes),
    }
}

fn lf_to_crlf<'a>(contents: &'a [u8], max_bytes: usize) -> io::Result<Cow<'a, [u8]>> {
    let mut lone_lf = 0usize;
    let mut prev = 0u8;
    for &b in contents {
        if b == b'\n' && prev != b'\r' {
            lone_lf += 1;
        }
        prev = b;
    }
    if lone_lf == 0 {
        return Ok(Cow::Borrowed(contents));
    }
    let out_len = contents
        .len()
        .checked_add(lone_lf)
        .filter(|&len| len <= max_bytes)
        .ok_or_else(|| too_large("source archive exceeds size limit"))?;
    let mut out = Vec::with_capacity(out_len);
    prev = 0;
    for &b in contents {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    Ok(Cow::Owned(out))
}

fn parse_gitattributes(
    data: &[u8],
    max_rules: usize,
    allow_macros: bool,
    macros: &mut BTreeMap<Vec<u8>, Vec<AttrToken>>,
) -> io::Result<Vec<Rule>> {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);

    // Pass 1 (top-level `.gitattributes` only): collect all `[attr]` macro
    // definitions first so rules and macros can reference macros defined later
    // in the file, and later redefinitions win.
    if allow_macros {
        let mut raw_macros: BTreeMap<Vec<u8>, &[u8]> = BTreeMap::new();
        for raw_line in data.split(|&b| b == b'\n') {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let line = trim_leading_ws(line);
            let Some(after_prefix) = line.strip_prefix(b"[attr]") else {
                continue;
            };
            let name_end = after_prefix
                .iter()
                .position(|&b| matches!(b, b' ' | b'\t'))
                .unwrap_or(after_prefix.len());
            let name = &after_prefix[..name_end];
            if name.is_empty() {
                continue;
            }
            if !macros.contains_key(name)
                && !raw_macros.contains_key(name)
                && macros.len() + raw_macros.len() >= MAX_GITATTRIBUTES_MACROS
            {
                return Err(too_large(".gitattributes exceeds macro limit"));
            }
            raw_macros.insert(name.to_vec(), &after_prefix[name_end..]);
        }
        if !raw_macros.is_empty() {
            let known_names: BTreeSet<&[u8]> = macros
                .keys()
                .chain(raw_macros.keys())
                .map(Vec::as_slice)
                .collect();
            let parsed_macros: Vec<(Vec<u8>, Vec<AttrToken>)> = raw_macros
                .iter()
                .map(|(name, rest)| {
                    (
                        name.clone(),
                        parse_attr_tokens(rest, |name| known_names.contains(name)),
                    )
                })
                .collect();
            for (name, tokens) in parsed_macros {
                macros.insert(name, tokens);
            }
        }
    }

    // Pass 2: parse pattern rules against the complete macro table.
    let mut rules = Vec::new();
    for raw_line in data.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let line = trim_leading_ws(line);
        if line.is_empty() || line[0] == b'#' || line.starts_with(b"[attr]") {
            continue;
        }
        let Some((pattern_bytes, quoted, rest)) = split_pattern(line) else {
            continue;
        };
        if pattern_bytes.is_empty() {
            continue;
        }
        // Negative patterns are disallowed in `.gitattributes`, and trailing
        // slashes match directories only (attributes apply to files).
        if (!quoted && pattern_bytes[0] == b'!') || pattern_bytes.ends_with(b"/") {
            continue;
        }
        let tokens = parse_attr_tokens(rest, |name| macros.contains_key(name));
        if tokens.is_empty() {
            continue;
        }
        if rules.len() >= max_rules {
            return Err(too_large(".gitattributes exceeds rule limit"));
        }
        let pattern = compile_pattern(&pattern_bytes);
        rules.push(Rule { pattern, tokens });
    }
    Ok(rules)
}

fn parse_attr_tokens(rest: &[u8], is_macro: impl Fn(&[u8]) -> bool) -> Vec<AttrToken> {
    let mut out = Vec::new();
    for token in rest.split(|&b| matches!(b, b' ' | b'\t')) {
        match token {
            b"" => {}
            b"text" => out.push(AttrToken::Text(TextAttr::Set)),
            b"-text" => out.push(AttrToken::Text(TextAttr::Unset)),
            b"!text" => out.push(AttrToken::Text(TextAttr::Unspecified)),
            b"text=auto" => out.push(AttrToken::Text(TextAttr::Auto)),
            b"eol=crlf" => out.push(AttrToken::Eol(Some(EolAttr::Crlf))),
            b"eol=lf" => out.push(AttrToken::Eol(Some(EolAttr::Lf))),
            b"-eol" | b"!eol" => out.push(AttrToken::Eol(None)),
            _ => {
                if let Some(name) = token.strip_prefix(b"-") {
                    if is_macro(name) {
                        out.push(AttrToken::Macro(name.to_vec(), MacroState::Unset));
                    }
                } else if let Some(name) = token.strip_prefix(b"!") {
                    if is_macro(name) {
                        out.push(AttrToken::Macro(name.to_vec(), MacroState::Unspecified));
                    }
                } else if is_macro(token) {
                    out.push(AttrToken::Macro(token.to_vec(), MacroState::Set));
                }
            }
        }
    }
    out
}

fn trim_leading_ws(mut line: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = line.split_first() {
        if matches!(first, b' ' | b'\t') {
            line = rest;
        } else {
            break;
        }
    }
    line
}

fn split_pattern(line: &[u8]) -> Option<(Vec<u8>, bool, &[u8])> {
    if line[0] == b'"' {
        let mut out = Vec::new();
        let mut i = 1;
        while i < line.len() {
            match line[i] {
                b'"' => {
                    let rest = &line[i + 1..];
                    if !rest.is_empty() && !matches!(rest[0], b' ' | b'\t') {
                        return None;
                    }
                    return Some((out, true, rest));
                }
                b'\\' => {
                    i += 1;
                    if i >= line.len() {
                        return None;
                    }
                    match line[i] {
                        b'"' => {
                            out.push(b'"');
                            i += 1;
                        }
                        b'\\' => {
                            out.push(b'\\');
                            i += 1;
                        }
                        b't' => {
                            out.push(b'\t');
                            i += 1;
                        }
                        b'n' => {
                            out.push(b'\n');
                            i += 1;
                        }
                        b'r' => {
                            out.push(b'\r');
                            i += 1;
                        }
                        b'a' => {
                            out.push(0x07);
                            i += 1;
                        }
                        b'b' => {
                            out.push(0x08);
                            i += 1;
                        }
                        b'f' => {
                            out.push(0x0c);
                            i += 1;
                        }
                        b'v' => {
                            out.push(0x0b);
                            i += 1;
                        }
                        d @ b'0'..=b'3'
                            if i + 2 < line.len()
                                && (b'0'..=b'7').contains(&line[i + 1])
                                && (b'0'..=b'7').contains(&line[i + 2]) =>
                        {
                            let val =
                                (d - b'0') * 64 + (line[i + 1] - b'0') * 8 + (line[i + 2] - b'0');
                            out.push(val);
                            i += 3;
                        }
                        other => {
                            out.push(other);
                            i += 1;
                        }
                    }
                }
                b => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        None
    } else {
        let end = line
            .iter()
            .position(|&b| matches!(b, b' ' | b'\t'))
            .unwrap_or(line.len());
        Some((line[..end].to_vec(), false, &line[end..]))
    }
}

fn compile_pattern(raw: &[u8]) -> Pattern {
    let (anchored, pat) = match raw.strip_prefix(b"/") {
        Some(rest) => (true, rest),
        None => (raw.contains(&b'/'), raw),
    };
    let has_glob = pat.iter().any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'));
    if !has_glob {
        return if anchored {
            Pattern::ExactPath(pat.to_vec())
        } else {
            Pattern::ExactBasename(pat.to_vec())
        };
    }
    let tokens = tokenize_glob(pat);
    if anchored {
        Pattern::GlobPath(tokens)
    } else {
        Pattern::GlobBasename(tokens)
    }
}

fn tokenize_glob(pat: &[u8]) -> Vec<Token> {
    tokenize(pat, &mut Items::default())
}

fn tokenize(pat: &[u8], items: &mut Items) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut at_segment_start = true;
    while i < pat.len() {
        if at_segment_start && pat[i..].starts_with(b"**/") {
            if !matches!(
                tokens.last(),
                Some(Token::LeadingDoubleStarSlash | Token::SlashDoubleStarSlash)
            ) {
                tokens.push(Token::LeadingDoubleStarSlash);
            }
            i += 3;
            at_segment_start = true;
            continue;
        }
        if pat[i..].starts_with(b"/**/") {
            tokens.push(Token::SlashDoubleStarSlash);
            i += 4;
            at_segment_start = true;
            continue;
        }
        if &pat[i..] == b"/**" {
            tokens.push(Token::Literal(b'/'));
            tokens.push(Token::AnyPath);
            break;
        }
        if at_segment_start && &pat[i..] == b"**" {
            tokens.push(Token::AnyPath);
            break;
        }
        at_segment_start = false;
        match pat[i] {
            b'*' => {
                if !matches!(tokens.last(), Some(Token::StarNonSlash)) {
                    tokens.push(Token::StarNonSlash);
                }
                i += 1;
            }
            b'?' => {
                tokens.push(Token::AnyNonSlash);
                i += 1;
            }
            b'\\' => {
                if i + 1 < pat.len() {
                    tokens.push(Token::Literal(pat[i + 1]));
                    i += 2;
                } else {
                    tokens.push(Token::Literal(b'\\'));
                    i += 1;
                }
            }
            b'[' => {
                if let Some((class, next_i)) = parse_char_class(pat, i, items) {
                    tokens.push(class);
                    i = next_i;
                } else {
                    tokens.push(Token::Literal(b'['));
                    i += 1;
                }
            }
            b => {
                tokens.push(Token::Literal(b));
                i += 1;
            }
        }
    }
    tokens
}

/// Where an item of a bracket expression started, such as a byte or a range.
///
/// What follows an item does not depend on the expression, and the glob goes on
/// after the end of a closed one. So an expression that comes to an item of an
/// earlier one is not closed either, and no part has to be read twice.
#[derive(Default)]
struct Items {
    seen: Vec<bool>,
    #[cfg(test)]
    count: usize,
}

impl Items {
    /// Whether an item started at the index `i` of `pattern` before.
    fn seen(&mut self, pattern: &[u8], i: usize) -> bool {
        #[cfg(test)]
        {
            self.count += 1;
        }
        self.seen.resize(pattern.len(), false);
        std::mem::replace(&mut self.seen[i], true)
    }
}

/// Parse the class that starts with the `[` at `start` and return the index
/// after it, or `None` if it is not closed.
fn parse_char_class(pat: &[u8], start: usize, items: &mut Items) -> Option<(Token, usize)> {
    debug_assert_eq!(pat[start], b'[');
    let mut i = start + 1;
    let negated = matches!(pat.get(i), Some(b'!' | b'^'));
    if negated {
        i += 1;
    }
    // The byte at `i`, which may be escaped, and the index after it.
    let literal = |i: usize| match pat[i] {
        b'\\' if i + 1 < pat.len() => (pat[i + 1], i + 2),
        byte => (byte, i + 1),
    };
    let bit = |byte: u8| (usize::from(byte >> 6), 1u64 << (byte & 63));
    let mut set = Box::new([0; 4]);
    let first = i;
    while i < pat.len() {
        if i > first {
            if pat[i] == b']' {
                if negated {
                    set.iter_mut().for_each(|bits| *bits = !*bits);
                }
                let (index, slash) = bit(b'/');
                set[index] &= !slash;
                return Some((Token::Class(set), i + 1));
            }
            if items.seen(pat, i) {
                return None;
            }
        }
        let (low, mut high);
        (low, i) = literal(i);
        high = low;
        if i + 1 < pat.len() && pat[i] == b'-' && pat[i + 1] != b']' {
            (high, i) = literal(i + 1);
        }
        for (index, bit) in (low..=high).map(bit) {
            set[index] |= bit;
        }
    }
    None
}

fn match_tokens(tokens: &[Token], text: &[u8], steps: &mut Steps) -> io::Result<bool> {
    // Most globs end like `*.txt`, and most files do not. Comparing the bytes at
    // the end first leaves little to do for them.
    let (mut tokens, mut text) = (tokens, text);
    while let [rest @ .., Token::Literal(expected)] = tokens {
        steps.take(1)?;
        match text {
            [start @ .., byte] if byte == expected => (tokens, text) = (rest, start),
            _ => return Ok(false),
        }
    }

    // `now[j]` tells for each `j` in `live` whether the tokens so far match the
    // first `j` bytes of the text. They match no other number of bytes.
    let n = text.len();
    steps.take(n)?;
    let mut now = vec![false; n + 1];
    let mut next = vec![false; n + 1];
    now[0] = true;
    let mut live = 0..1;
    for token in tokens {
        // The next numbers of bytes that are possible.
        let places = match token {
            Token::Literal(_) | Token::AnyNonSlash | Token::Class(_) => {
                live.start + 1..live.end.min(n) + 1
            }
            _ => live.start..n + 1,
        };
        steps.take(places.len() + 1)?;
        let is_live = |j: usize| live.contains(&j) && now[j];
        let mut one = |matches: &dyn Fn(u8) -> bool| {
            for j in places.clone() {
                next[j] = now[j - 1] && matches(text[j - 1]);
            }
        };
        match token {
            Token::Literal(expected) => one(&|byte| byte == *expected),
            Token::AnyNonSlash => one(&|byte| byte != b'/'),
            Token::Class(set) => {
                one(&|byte| set[usize::from(byte >> 6)] >> (byte & 63) & 1 == 1);
            }
            Token::StarNonSlash => {
                let mut matched = false;
                for j in places.clone() {
                    matched = is_live(j) || matched && text[j - 1] != b'/';
                    next[j] = matched;
                }
            }
            Token::AnyPath => {
                let mut matched = false;
                for j in places.clone() {
                    matched |= is_live(j);
                    next[j] = matched;
                }
            }
            Token::LeadingDoubleStarSlash => {
                let mut seen = false;
                for j in places.clone() {
                    let live = is_live(j);
                    next[j] = live || seen && text[j - 1] == b'/';
                    seen |= live;
                }
            }
            Token::SlashDoubleStarSlash => {
                let mut seen_slash = false;
                for j in places.clone() {
                    next[j] = seen_slash && text[j - 1] == b'/';
                    seen_slash |= is_live(j) && text.get(j) == Some(&b'/');
                }
            }
        }
        std::mem::swap(&mut now, &mut next);
        // Leave out what does not match at both ends.
        let Some(first) = places.clone().find(|&j| now[j]) else {
            return Ok(false);
        };
        let last = places.rev().find(|&j| now[j]).unwrap_or(first);
        live = first..last + 1;
    }
    Ok(live.end == n + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(stack: &mut AttributeStack, dir_depth: usize, data: &[u8]) {
        stack.push(dir_depth, data, &mut Steps::default()).unwrap();
    }

    fn checkout_eol(stack: &AttributeStack, path: &[&[u8]]) -> CheckoutEol {
        stack.checkout_eol(path, &mut Steps::default()).unwrap()
    }

    #[test]
    fn anchored_and_glob_patterns_resolve_with_overrides() {
        let mut stack = AttributeStack::default();
        push(
            &mut stack,
            0,
            b"\
# comment
/tools/ci/appveyor/appveyor_build.cmd text eol=crlf
*.cmd eol=crlf
/scripts/unix.cmd -text
/scripts/bin.cmd binary
/scripts/lf.cmd eol=lf
/scripts/auto.cmd text=auto eol=crlf
\"quoted dir/file.txt\" eol=crlf
a/**/z.txt eol=crlf
",
        );

        assert_eq!(
            checkout_eol(
                &stack,
                &[b"tools", b"ci", b"appveyor", b"appveyor_build.cmd"]
            ),
            CheckoutEol::Crlf
        );
        assert_eq!(
            checkout_eol(&stack, &[b"other", b"run.cmd"]),
            CheckoutEol::Crlf
        );
        assert_eq!(
            checkout_eol(&stack, &[b"scripts", b"unix.cmd"]),
            CheckoutEol::Raw
        );
        assert_eq!(
            checkout_eol(&stack, &[b"scripts", b"bin.cmd"]),
            CheckoutEol::Raw
        );
        assert_eq!(
            checkout_eol(&stack, &[b"scripts", b"lf.cmd"]),
            CheckoutEol::Raw
        );
        assert_eq!(
            checkout_eol(&stack, &[b"scripts", b"auto.cmd"]),
            CheckoutEol::AutoCrlf
        );
        assert_eq!(
            checkout_eol(&stack, &[b"quoted dir", b"file.txt"]),
            CheckoutEol::Crlf
        );
        assert_eq!(checkout_eol(&stack, &[b"a", b"z.txt"]), CheckoutEol::Crlf);
        assert_eq!(
            checkout_eol(&stack, &[b"a", b"b", b"c", b"z.txt"]),
            CheckoutEol::Crlf
        );
        assert_eq!(
            checkout_eol(&stack, &[b"a", b"other.txt"]),
            CheckoutEol::Raw
        );
    }

    #[test]
    fn nested_gitattributes_scope_and_pop() {
        let mut stack = AttributeStack::default();
        push(&mut stack, 0, b"*.cmd eol=crlf\n");
        push(&mut stack, 1, b"/local.cmd -text\n*.txt eol=crlf\n");

        assert_eq!(
            checkout_eol(&stack, &[b"sub", b"local.cmd"]),
            CheckoutEol::Raw
        );
        assert_eq!(
            checkout_eol(&stack, &[b"sub", b"deep", b"local.cmd"]),
            CheckoutEol::Crlf
        );
        assert_eq!(
            checkout_eol(&stack, &[b"sub", b"deep", b"note.txt"]),
            CheckoutEol::Crlf
        );

        stack.pop();
        assert_eq!(
            checkout_eol(&stack, &[b"other", b"note.txt"]),
            CheckoutEol::Raw
        );
        assert_eq!(
            checkout_eol(&stack, &[b"other", b"local.cmd"]),
            CheckoutEol::Crlf
        );
    }

    #[test]
    fn apply_eol_converts_lone_lf_and_respects_binary_and_budget() {
        let converted = apply_eol(b"a\nb\r\nc\n", CheckoutEol::Crlf, 1024).unwrap();
        assert_eq!(converted.as_ref(), b"a\r\nb\r\nc\r\n");

        // Existing CRLF is borrowed without reallocation.
        let untouched = apply_eol(b"a\r\nb\r\n", CheckoutEol::Crlf, 1024).unwrap();
        assert!(matches!(untouched, Cow::Borrowed(_)));

        // AutoCrlf skips blobs containing NUL bytes or existing CRLF.
        let bin = apply_eol(b"a\0b\n", CheckoutEol::AutoCrlf, 1024).unwrap();
        assert_eq!(bin.as_ref(), b"a\0b\n");
        let mixed = apply_eol(b"a\r\nb\n", CheckoutEol::AutoCrlf, 1024).unwrap();
        assert_eq!(mixed.as_ref(), b"a\r\nb\n");
        let plain = apply_eol(b"a\nb\n", CheckoutEol::AutoCrlf, 1024).unwrap();
        assert_eq!(plain.as_ref(), b"a\r\nb\r\n");

        // Enforces byte budget.
        let err = apply_eol(b"a\nb\n", CheckoutEol::Crlf, 5).unwrap_err();
        assert_eq!(err.to_string(), "source archive exceeds size limit");
    }

    #[test]
    fn top_level_attr_macros_expand_and_subdirectory_macros_are_ignored() {
        let mut stack = AttributeStack::default();
        push(
            &mut stack,
            0,
            b"\
*.fwd forward_macro
*.redef redef_macro
[attr]redef_macro eol=lf
[attr]chain_a chain_b
[attr]chain_b text eol=crlf
[attr]cycle_a cycle_b
[attr]cycle_b cycle_a
*.chain chain_a
*.cyc cycle_a
*.bat text eol=crlf
/keep_independent.bat -winscript
*.cmd winscript
/blocked.cmd -winscript
[attr]winscript text eol=crlf
[attr]forward_macro text eol=crlf
[attr]redef_macro text eol=crlf
",
        );
        push(
            &mut stack,
            1,
            b"\
[attr]submacro text eol=crlf
*.ps1 submacro
*.subcmd winscript
",
        );

        // Forward-defined, redefined, and chained macros expand.
        assert_eq!(checkout_eol(&stack, &[b"a.fwd"]), CheckoutEol::Crlf);
        assert_eq!(checkout_eol(&stack, &[b"a.redef"]), CheckoutEol::Crlf);
        assert_eq!(checkout_eol(&stack, &[b"a.chain"]), CheckoutEol::Crlf);
        // Cyclic macros terminate cleanly without converting.
        assert_eq!(checkout_eol(&stack, &[b"a.cyc"]), CheckoutEol::Raw);
        // `-winscript` blocks earlier `winscript`, but does NOT clear
        // independently assigned `text eol=crlf`.
        assert_eq!(checkout_eol(&stack, &[b"run.cmd"]), CheckoutEol::Crlf);
        assert_eq!(checkout_eol(&stack, &[b"blocked.cmd"]), CheckoutEol::Raw);
        assert_eq!(
            checkout_eol(&stack, &[b"keep_independent.bat"]),
            CheckoutEol::Crlf
        );
        // Top-level macro is visible inside subdirectories.
        assert_eq!(
            checkout_eol(&stack, &[b"sub", b"build.subcmd"]),
            CheckoutEol::Crlf
        );
        // Subdirectory `[attr]` definitions are ignored per gitattributes(5).
        assert_eq!(
            checkout_eol(&stack, &[b"sub", b"build.ps1"]),
            CheckoutEol::Raw
        );
    }

    /// Pseudorandom indices below `below`, the same ones in each run.
    fn indices() -> impl FnMut(usize) -> usize {
        let mut state: u64 = 1;
        move |below| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 33) as usize % below
        }
    }

    #[test]
    fn matches_like_a_simple_matcher() {
        fn takes(token: &Token, text: &[u8]) -> bool {
            match (token, text) {
                (Token::Literal(expected), [byte]) => byte == expected,
                (Token::AnyNonSlash, [byte]) => *byte != b'/',
                (Token::Class(set), [byte]) => set[usize::from(byte >> 6)] >> (byte & 63) & 1 == 1,
                (Token::StarNonSlash, _) => !text.contains(&b'/'),
                (Token::AnyPath, _) => true,
                (Token::LeadingDoubleStarSlash, _) => text.is_empty() || text.ends_with(b"/"),
                (Token::SlashDoubleStarSlash, _) => text.starts_with(b"/") && text.ends_with(b"/"),
                _ => false,
            }
        }
        fn simple(tokens: &[Token], text: &[u8]) -> bool {
            let Some((token, tokens)) = tokens.split_first() else {
                return text.is_empty();
            };
            let ends = 0..=text.len();
            ends.into_iter()
                .any(|end| takes(token, &text[..end]) && simple(tokens, &text[end..]))
        }
        let mut index = indices();
        let mut found = [0; 2];
        for _ in 0..20_000 {
            let mut word = |parts: &[&str], most| -> String {
                (0..index(most))
                    .map(|_| parts[index(parts.len())])
                    .collect()
            };
            let parts = [
                "*", "?", "a", "b", "/", "[!a]", "[/b]", "**/", "/**/", "/**",
            ];
            let pattern = word(&parts, 7);
            let text = word(&["a", "b", "/"], 9);
            let tokens = tokenize_glob(pattern.as_bytes());
            let matched = match_tokens(&tokens, text.as_bytes(), &mut Steps::default());
            let expected = simple(&tokens, text.as_bytes());
            assert_eq!(matched.unwrap(), expected, "{pattern} {text}");
            found[usize::from(expected)] += 1;
        }
        assert!(found.iter().all(|&n| n > 1_000), "{found:?}");
    }

    #[test]
    fn no_part_of_a_glob_is_read_twice() {
        let mut index = indices();
        for _ in 0..2_000 {
            let bytes = b"[[[]!-\\a*";
            let glob: Vec<u8> = (0..60).map(|_| bytes[index(bytes.len())]).collect();
            let mut items = Items::default();
            tokenize(&glob, &mut items);
            // Once for the item, and once more for each class that ends there.
            let count = glob.len() + glob.iter().filter(|&&b| b == b'[').count();
            assert!(items.count <= count, "{}", glob.escape_ascii());
        }
    }

    #[test]
    fn counts_the_work_of_all_files() {
        let limit = |steps: u64, run: &dyn Fn(&mut Steps) -> io::Result<()>| {
            run(&mut Steps(steps)).unwrap();
            let error = run(&mut Steps(steps - 1)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        };
        let rules = b"[attr]m eol=crlf\n* -m\n*.a eol=lf\nb text\n";
        limit((PARSE_STEPS * rules.len()) as u64, &|steps| {
            AttributeStack::default().push(0, rules, steps)
        });
        let mut stack = AttributeStack::default();
        push(&mut stack, 0, rules);
        // For each of two files: 4 for its path and 3 for the rules. The last byte
        // is not that of the second one. The first one takes 1 for its attribute,
        // 2 for its macro, 3 for the text and 4 for the part before it.
        limit(2 * (4 + 3 + 1 + 1 + 2 + 3 + 4), &|steps| {
            stack.checkout_eol(&[b"c.d"], steps)?;
            stack.checkout_eol(&[b"c.d"], steps).map(|_| ())
        });
    }
}
