//! Import one large, flat attribute set without retaining every field's AST.
//! Validate each field now, keeping its source, position and free variables.
//! Only fields that evaluation actually forces get a persistent syntax tree.
use super::{
    Bindings, Expr, IdentifierOrder, Name, ParseState, Parser, Position, Token, position::Cursor,
    tokenize, validate,
};
use crate::{Error, Result, bundle::Origin};
use std::cell::{Cell, OnceCell};
use std::collections::HashSet;
use std::rc::Rc;

// The pinned Hackage package set is 16,633,890 bytes and 1,782,217 tokens.
// File, path and evaluation work are still shared with ordinary modules.
pub(crate) const MAX_BYTES: usize = 16 << 20;
/// Large modules with different bytes per evaluation. A flake that locks two
/// nixpkgs revisions can use Haskell packages of both.
pub(crate) const MAX_MODULES: usize = 2;
const MAX_TOKENS: usize = 2 << 20;
const MAX_FIELDS: usize = 32_768;
const FIELD_TOKENS: usize = 8192;
const RETAINED_TOKENS: usize = 128 << 10;

/// The validated fields of a module. They depend on its bytes alone, so files
/// with equal bytes share them. Whatever names a file (its origin, positions
/// and every syntax tree) stays with that file.
pub(crate) struct Module {
    opening: usize,
    closing: usize,
    fields: Vec<Field>,
    // Forced fields of all the files count together.
    remaining: Rc<Cell<usize>>,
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
    tokens: usize,
    // Line and column of the value.
    at: (u32, u32),
}

pub(crate) struct Part {
    body: Rc<Body>,
    origin: Rc<Origin>,
    file: Rc<str>,
    remaining: Rc<Cell<usize>>,
    expr: OnceCell<Result<Expr>>,
}

#[derive(Clone, Copy)]
pub(super) struct Compact<'a> {
    pub(super) opening: usize,
    source: &'a str,
    module: &'a OnceCell<Module>,
}

/// Parse a file, or only its wrapper if `module` holds the fields of an
/// earlier file. The caller must have compared the bytes of the two.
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
    let (tokens, opening) = if let Some(module) = module.get() {
        // Braces are whole tokens here, so both ends read as they did before.
        let mut tokens = tokenize(&source[..=module.opening], true, &state)?;
        tokens.pop();
        let end = tokenize(&source[module.closing..], true, &state)?;
        tokens.extend(end.into_iter().map(|token| Token {
            offset: token.offset + module.closing,
            ..token
        }));
        (tokens, module.opening)
    } else {
        let tokens = tokenize(source, true, &state)?;
        let opening = trailing_set(&tokens)?;
        (tokens, opening)
    };
    let mut parser = Parser {
        compact: Some(Compact {
            opening,
            source,
            module,
        }),
        stop: tokens.len().saturating_sub(FIELD_TOKENS),
        cursor: Some(Cursor::new(file, source)),
        origin: Some(Rc::new(origin)),
        tokens: &tokens,
    };
    let expr = parser.expression(0)?;
    if parser.compact.is_some() || parser.tokens.len() != 1 {
        return Err(Error::Limit);
    }
    // Symbol order is fixed by the original file, never by demand order.
    order.record(&tokens, RETAINED_TOKENS)?;
    Ok(expr)
}

// Let the ordinary grammar parse the wrapper, including a let expression
// or a call like makeScope scope (self: { ... }). Keep the entire wrapper
// within the existing header budget. The lexer includes interpolation
// braces in the surrounding string or path segments.
fn trailing_set(tokens: &[Token<'_>]) -> Result<usize> {
    let (last, close) = tokens
        .iter()
        .enumerate()
        .rev()
        .skip(1)
        .find(|(_, token)| token.text != ")")
        .ok_or(Error::Limit)?;
    if close.text != "}" {
        return Err(Error::Limit);
    }
    let mut depth = 1;
    for (i, token) in tokens[..last].iter().enumerate().rev() {
        if token.text.ends_with('{') {
            depth -= 1;
            if depth == 0 {
                if token.text != "{" || i + tokens.len() - last - 1 > FIELD_TOKENS {
                    return Err(Error::Limit);
                }
                return Ok(token.offset);
            }
        }
        if token.text.starts_with('}') {
            depth += 1;
        }
    }
    Err(Error::Limit)
}

pub(super) fn set(parser: &mut Parser<'_>, compact: Compact<'_>, depth: usize) -> Result<Expr> {
    if depth > 62 {
        return Err(Error::Limit);
    }
    let origin = parser.origin.clone().ok_or(Error::Limit)?;
    let file = parser.cursor.as_ref().ok_or(Error::Limit)?.file();
    if compact.module.get().is_none() {
        let module = fields(parser, compact, depth)?;
        compact.module.set(module).map_err(|_| Error::Limit)?;
    } else {
        parser.expect("}", "closing brace")?;
    }
    // Only bounded closing parentheses and the end marker remain.
    parser.stop = 0;
    let module = compact.module.get().ok_or(Error::Limit)?;
    let mut fields = Box::<Bindings>::default();
    for Field { key, at, body } in &module.fields {
        let part = Part {
            body: body.clone(),
            origin: origin.clone(),
            file: file.clone(),
            remaining: module.remaining.clone(),
            expr: OnceCell::new(),
        };
        fields.assign(
            Name::Static(key.clone()),
            Expr::Compact(Box::new(part)),
            Some(position(&file, *at)),
        )?;
    }
    fields.named.freeze();
    Ok(Expr::Set {
        recursive: false,
        fields,
    })
}

fn position(file: &Rc<str>, (line, column): (u32, u32)) -> Position {
    Position {
        file: file.clone(),
        line,
        column,
    }
}

fn fields(parser: &mut Parser<'_>, compact: Compact<'_>, depth: usize) -> Result<Module> {
    let source = compact.source;
    let mut free_budget = RETAINED_TOKENS;
    let mut fields = Vec::new();
    let mut keys = HashSet::new();
    let closing = loop {
        parser.stop = parser.tokens.len().saturating_sub(FIELD_TOKENS);
        let offset = parser.tokens[0].offset;
        if parser.eat("}") {
            break offset;
        }
        if fields.len() >= MAX_FIELDS {
            return Err(Error::Limit);
        }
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
        free_budget = free_budget.checked_sub(free.len()).ok_or(Error::Limit)?;
        let body = Rc::new(Body {
            free,
            source: source[start..end].into(),
            tokens: count - parser.tokens.len(),
            at: (part_pos.line, part_pos.column),
        });
        parser.expect(";", "semicolon")?;
        if !keys.insert(key.clone()) {
            return Err(Error::Duplicate(key));
        }
        fields.push(Field {
            key,
            at: (pos.line, pos.column),
            body,
        });
    };
    Ok(Module {
        opening: compact.opening,
        closing,
        fields,
        remaining: Rc::new(Cell::new(RETAINED_TOKENS)),
    })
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
            compact: None,
            stop: 0,
            cursor: Some(Cursor::resume(&body.source, position(&self.file, body.at))),
            origin: Some(self.origin.clone()),
            tokens: &tokens,
        };
        let expr = parser.expression(0)?;
        parser.expect("", "end of expression")?;
        Ok(expr)
    }
}
