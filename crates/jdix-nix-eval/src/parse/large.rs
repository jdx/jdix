//! Import one large module without retaining every field's AST. The module ends
//! in a flat attribute set. Its wrapper can also bind large flat sets in a let,
//! as node2nix does for the sources that its packages share.
//! Validate each field now, keeping its source, position and free variables.
//! Only fields that evaluation actually forces get a persistent syntax tree.
use super::{
    Bindings, Expr, IdentifierOrder, Name, ParseState, Parser, Position, Token, lexer,
    position::{Cursor, File},
    tokenize, validate,
};
use crate::{Error, Result, bundle::Origin};
use std::cell::{Cell, OnceCell};
use std::rc::Rc;

// The Hackage package set of nixpkgs dc6ea027 is 16,809,446 bytes and 1,798,220
// tokens, and has 19,587 fields. It grew by 175,556 bytes in two months. At its
// density, MAX_TOKENS is enough for 19.6 million bytes.
// The node2nix package set of nixpkgs 0b07d495 is 5,276,335 bytes and about
// 475,000 tokens: 8,924 shared sources and 378 packages.
// File, path and evaluation work are still shared with ordinary modules.
pub(crate) const MAX_BYTES: usize = 20 << 20;
/// Large modules with different bytes per evaluation. A flake that locks two
/// nixpkgs revisions can use Haskell packages of both.
pub(crate) const MAX_MODULES: usize = 2;
const MAX_TOKENS: usize = 2 << 20;
const MAX_FIELDS: usize = 32_768;
const FIELD_TOKENS: usize = 8192;
const RETAINED_TOKENS: usize = 128 << 10;

/// The validated flat sets of a module. They depend on its bytes alone, so
/// files with equal bytes share them. Whatever names a file (its origin,
/// positions and every syntax tree) stays with that file.
pub(crate) struct Module {
    sets: Vec<Set>,
    // Forced fields of all the files count together.
    remaining: Rc<Cell<usize>>,
}

/// One set and the offsets of its braces.
struct Set {
    opening: usize,
    closing: usize,
    fields: Vec<Field>,
}

struct Field {
    key: String,
    // Line and column of the key.
    at: (u32, u32),
    body: Rc<Body>,
}

struct Body {
    free: Vec<String>,
    source: Box<str>,
    kind: Kind,
    tokens: usize,
    // Line and column of the value.
    at: (u32, u32),
}

/// The sets of one module that keep only the source of their fields. All of
/// them share the module's field, free variable and forced token budgets.
pub(super) struct Sets<'a> {
    // Offsets of the opening braces, the next one last.
    openings: Vec<usize>,
    source: &'a str,
    fields: usize,
    free: usize,
    remaining: Rc<Cell<usize>>,
    // The sets of an earlier file with the same bytes, in source order.
    shared: Option<std::slice::Iter<'a, Set>>,
    // Otherwise the sets that this file has read so far.
    read: Vec<Set>,
}

impl Sets<'_> {
    pub(super) fn starts_at(&self, offset: usize) -> bool {
        self.openings.last() == Some(&offset)
    }
}

// What a field's binding needs to know about its value.
enum Kind {
    Set,
    // The field's name, which printing shows.
    Function(Rc<str>),
    Other,
}

pub(crate) struct Part {
    body: Rc<Body>,
    origin: Rc<Origin>,
    file: Rc<File>,
    remaining: Rc<Cell<usize>>,
    expr: OnceCell<Result<Expr>>,
}

/// Parse a file, or only its wrapper if `module` holds the sets of an earlier
/// file. The caller must have compared the bytes of the two.
pub(crate) fn parse(
    source: &str,
    origin: Origin,
    file: &str,
    order: &IdentifierOrder,
    module: &OnceCell<Module>,
) -> Result<Expr> {
    if source.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let state = ParseState::archive(MAX_TOKENS, MAX_BYTES);
    let shared = module.get();
    let (tokens, openings) = if let Some(module) = shared {
        let tokens = wrapper(source, &module.sets, &state)?;
        (
            tokens,
            module.sets.iter().rev().map(|s| s.opening).collect(),
        )
    } else {
        let tokens = tokenize(source, true, &state)?;
        let openings = flat_sets(&tokens)?;
        (tokens, openings)
    };
    let remaining = shared.map_or_else(
        || Rc::new(Cell::new(RETAINED_TOKENS)),
        |module| module.remaining.clone(),
    );
    let origin = Rc::new(origin);
    let mut parser = Parser {
        compact: Some(Sets {
            openings,
            source,
            fields: MAX_FIELDS,
            free: RETAINED_TOKENS,
            remaining,
            shared: shared.map(|module| module.sets.iter()),
            read: Vec::new(),
        }),
        uses: None,
        stop: tokens.len().saturating_sub(FIELD_TOKENS),
        cursor: Some(Cursor::new(file, source, Some(&origin))),
        origin: Some(origin),
        tokens: &tokens,
        operators: false,
    };
    let expr = parser.expression(0)?;
    let sets = parser.compact.take().ok_or(Error::Limit)?;
    if !sets.openings.is_empty() || parser.tokens.len() != 1 {
        return Err(Error::Limit);
    }
    // Symbol order is fixed by the original file, never by demand order.
    order.record(&tokens, RETAINED_TOKENS)?;
    if shared.is_none() {
        let read = Module {
            sets: sets.read,
            remaining: sets.remaining,
        };
        module.set(read).map_err(|_| Error::Limit)?;
    }
    order.note_operators(&parser);
    Ok(expr)
}

/// Read a file without the fields of its sets. Their braces are whole tokens,
/// so the rest reads as it does in the complete file.
fn wrapper<'a>(source: &'a str, sets: &[Set], state: &ParseState) -> Result<Vec<Token<'a>>> {
    let mut tokens = Vec::<Token<'a>>::new();
    let mut start = 0;
    let ends = sets.iter().map(|set| (set.opening + 1, set.closing));
    for (end, next) in ends.chain([(source.len(), 0)]) {
        // Drop the end marker of the previous piece.
        tokens.pop();
        let piece = tokenize(&source[start..end], true, state)?;
        tokens.extend(piece.into_iter().map(|token| Token {
            offset: token.offset + start,
            ..token
        }));
        start = next;
    }
    Ok(tokens)
}

// Let the ordinary grammar parse the wrapper, including a let expression
// or a call like makeScope scope (self: { ... }). Keep the entire wrapper
// within the existing header budget. If it is larger, read the largest flat
// sets that are the whole value of a let binding like the trailing set, until
// the rest fits. At least one set must be flat.
// The lexer includes interpolation braces in the surrounding string or path
// segments. Return the opening braces from last to first.
fn flat_sets(tokens: &[Token<'_>]) -> Result<Vec<usize>> {
    let (last, end) = tokens
        .iter()
        .enumerate()
        .rev()
        .skip(1)
        .find(|(_, token)| token.text != ")")
        .ok_or(Error::Limit)?;
    if end.text != "}" {
        return Err(Error::Limit);
    }
    let mut openings = Vec::new();
    // Token counts and brace indices of the sets that a let binds.
    let mut bound = Vec::new();
    let mut wrapper = tokens.len();
    let mut depth = 0_usize;
    let mut close = last;
    for (i, token) in tokens[..=last].iter().enumerate().rev() {
        if token.text.ends_with('{') {
            // The grammar reports an unmatched brace in the wrapper.
            let Some(outer) = depth.checked_sub(1) else {
                break;
            };
            depth = outer;
            if depth == 0 {
                let trailing = close == last;
                if trailing && token.text != "{" {
                    return Err(Error::Limit);
                }
                let count = close - i + 1;
                let before = i.checked_sub(1).map_or("", |i| tokens[i].text);
                if trailing {
                    if before != "rec" && is_flat(&tokens[i + 1..=close]) {
                        openings.push(token.offset);
                        wrapper -= count;
                    }
                } else if token.text == "{" && before == "=" && tokens[close + 1].text == ";" {
                    bound.push((count, i, close));
                }
            }
        }
        if token.text.starts_with('}') {
            if depth == 0 {
                close = i;
            }
            depth += 1;
        }
    }
    // Take the largest bound sets out until the rest fits. The ordinary
    // grammar has to read the ones that aren't flat.
    bound.sort_unstable();
    while wrapper > FIELD_TOKENS || openings.is_empty() {
        let (count, open, close) = bound.pop().ok_or(Error::Limit)?;
        if is_flat(&tokens[open + 1..=close]) {
            openings.push(tokens[open].offset);
            wrapper -= count;
        }
    }
    openings.sort_unstable_by(|a, b| b.cmp(a));
    Ok(openings)
}

// Whether each binding of a set has one static name, as `set` requires. The
// tokens start after the opening brace and include the closing one. Anything
// else that is wrong with the set is left for the parser to report.
fn is_flat(tokens: &[Token<'_>]) -> bool {
    let text = |i: usize| tokens.get(i).map_or("", |token| token.text);
    // The let, with and assert keywords of a value whose own semicolons
    // are still to come. A let has any number of them, up to its in.
    let mut open = Vec::new();
    let mut depth = 0_usize;
    let mut named = false;
    for (i, token) in tokens.iter().enumerate() {
        if !named {
            let next = match token.text {
                "}" => return true,
                "inherit" => return false,
                "${" => match static_name(&tokens[i + 1..]) {
                    Some(count) => i + 1 + count,
                    None => return false,
                },
                name if name.ends_with('{') => return false,
                _ => i + 1,
            };
            if text(next) == "." {
                return false;
            }
            named = true;
        }
        let closes = token.text.starts_with('}') || matches!(token.text, ")" | "]");
        depth = depth.saturating_sub(usize::from(closes));
        if token.text.ends_with('{') || matches!(token.text, "(" | "[") {
            depth += 1;
        } else if depth == 0 {
            match (token.text, open.last()) {
                (word @ ("let" | "with" | "assert"), _) => open.push(word),
                ("in", Some(_)) => {
                    open.pop();
                }
                (";", None) => named = false,
                (";", Some(&"with" | &"assert")) => {
                    open.pop();
                }
                _ => {}
            }
        }
    }
    true
}

// The token count of a static name after its opening ${, with the closing
// brace. The grammar also accepts a string without interpolation there, in any
// number of parentheses, which it requires to match.
fn static_name(tokens: &[Token<'_>]) -> Option<usize> {
    let run = |from: usize, paren: &str| {
        let rest = tokens.iter().skip(from);
        from + rest.take_while(|token| token.text == paren).count()
    };
    let literal = run(0, "(");
    let text = tokens.get(literal)?.text;
    let quoted = text.starts_with('"') || text.starts_with("''");
    let end = run(literal + 1, ")");
    let whole = (quoted || lexer::uri_token(text)) && tokens.get(end)?.text == "}";
    whole.then_some(end + 1)
}

/// Parse the set whose opening brace the parser just consumed.
pub(super) fn set(parser: &mut Parser<'_>, depth: usize) -> Result<Expr> {
    if depth > 62 {
        return Err(Error::Limit);
    }
    let origin = parser.origin.clone().ok_or(Error::Limit)?;
    let file = parser.cursor.as_ref().ok_or(Error::Limit)?.file();
    // Nested expressions are ordinary syntax and cannot start another set.
    let mut sets = parser.compact.take().ok_or(Error::Limit)?;
    let opening = sets.openings.pop().ok_or(Error::Limit)?;
    let set = if let Some(shared) = &mut sets.shared {
        parser.expect("}", "closing brace")?;
        shared.next().ok_or(Error::Limit)?
    } else {
        let set = read(parser, &mut sets, opening, depth)?;
        sets.read.push(set);
        sets.read.last().ok_or(Error::Limit)?
    };
    let mut fields = Box::<Bindings>::default();
    for Field { key, at, body } in &set.fields {
        let part = Part {
            body: body.clone(),
            origin: origin.clone(),
            file: file.clone(),
            remaining: sets.remaining.clone(),
            expr: OnceCell::new(),
        };
        fields.assign(
            Name::Static(key.clone()),
            Expr::Compact(Box::new(part)),
            Some(position(&file, *at)),
        )?;
    }
    fields.named.freeze();
    // After the trailing set only bounded closing parentheses and the end
    // marker remain. Otherwise continue with the bounded wrapper.
    parser.stop = if sets.openings.is_empty() {
        0
    } else {
        parser.tokens.len().saturating_sub(FIELD_TOKENS)
    };
    parser.compact = Some(sets);
    Ok(Expr::Set {
        recursive: false,
        fields,
    })
}

fn position(file: &Rc<File>, (line, column): (u32, u32)) -> Position {
    Position {
        file: file.clone(),
        line,
        column,
    }
}

fn read(parser: &mut Parser<'_>, sets: &mut Sets<'_>, opening: usize, depth: usize) -> Result<Set> {
    let mut fields = Vec::new();
    let closing = loop {
        parser.stop = parser.tokens.len().saturating_sub(FIELD_TOKENS);
        let offset = parser.tokens[0].offset;
        if parser.eat("}") {
            break offset;
        }
        sets.fields = sets.fields.checked_sub(1).ok_or(Error::Limit)?;
        let pos = parser.position().ok_or(Error::Limit)?;
        let Name::Static(key) = parser.name(depth)? else {
            return Err(Error::Limit);
        };
        parser.expect("=", "equals sign")?;
        let start = parser.tokens[0].offset;
        let count = parser.tokens.len();
        let part_pos = parser.position().ok_or(Error::Limit)?;
        let value = parser.expression(depth + 1)?;
        let end = parser.tokens[0].offset;
        let free = validate::free_names(&value)?;
        sets.free = sets.free.checked_sub(free.len()).ok_or(Error::Limit)?;
        let body = Rc::new(Body {
            free,
            source: sets.source[start..end].into(),
            kind: match value {
                Expr::Set { .. } => Kind::Set,
                Expr::Lambda(_) => Kind::Function(key.as_str().into()),
                _ => Kind::Other,
            },
            tokens: count - parser.tokens.len(),
            at: (part_pos.line, part_pos.column),
        });
        parser.expect(";", "semicolon")?;
        fields.push(Field {
            key,
            at: (pos.line, pos.column),
            body,
        });
    };
    Ok(Set {
        opening,
        closing,
        fields,
    })
}

/// Whether a value is a set, which another binding of its name can extend.
pub(super) fn is_set(expr: &Expr) -> bool {
    match expr {
        Expr::Compact(part) => matches!(part.body.kind, Kind::Set),
        expr => matches!(expr, Expr::Set { .. }),
    }
}

/// Replace a field that a dotted binding or another set may extend with its
/// syntax tree. It counts as a forced field.
pub(super) fn expand(expr: &mut Expr) -> Result<()> {
    if let Expr::Compact(part) = expr {
        *expr = part.expr.take().unwrap_or_else(|| part.reparse())?;
    }
    Ok(())
}

impl Part {
    pub(super) fn free(&self) -> &[String] {
        &self.body.free
    }

    pub(crate) fn reparse_cost(&self) -> usize {
        if self.expr.get().is_some() {
            0
        } else {
            self.body.tokens * 128 + self.body.source.len()
        }
    }

    pub(crate) fn get(&self) -> Result<&Expr> {
        self.expr
            .get_or_init(|| self.reparse())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn reparse(&self) -> Result<Expr> {
        let body = &self.body;
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(body.tokens)
                .ok_or(Error::Limit)?,
        );
        // Allow one extra lexer step for trailing whitespace before the semicolon.
        let state = ParseState::archive(body.tokens + 1, body.source.len());
        let tokens = tokenize(&body.source, true, &state)?;
        if tokens.len() != body.tokens + 1 {
            return Err(Error::Limit);
        }
        let mut parser = Parser {
            uses: None,
            compact: None,
            stop: 0,
            cursor: Some(Cursor::resume(&body.source, position(&self.file, body.at))),
            origin: Some(self.origin.clone()),
            tokens: &tokens,
            // The first pass over the whole file already noted its names.
            operators: false,
        };
        let mut expr = parser.expression(0)?;
        parser.expect("", "end of expression")?;
        if let (Expr::Lambda(lambda), Kind::Function(name)) = (&mut expr, &self.body.kind) {
            lambda.set_name(name);
        }
        Ok(expr)
    }
}
