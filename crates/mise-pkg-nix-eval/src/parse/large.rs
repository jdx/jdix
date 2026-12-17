//! Import one large, flat attribute set without retaining every field's AST.
//! Validate each field now, keeping its source, position and free variables.
//! Only fields that evaluation actually forces get a persistent syntax tree.
use super::{
    Bindings, Expr, IdentifierOrder, Name, ParseState, Parser, Position, position::Cursor,
    tokenize, validate,
};
use crate::{Error, Result, bundle::Origin};
use std::cell::{Cell, OnceCell};
use std::rc::Rc;

// The pinned Hackage package set is 16,633,890 bytes and 1,782,217 tokens.
// File, path and evaluation work are still shared with ordinary modules.
pub(crate) const MAX_BYTES: usize = 16 << 20;
const MAX_TOKENS: usize = 2 << 20;
const MAX_FIELDS: usize = 32_768;
const FIELD_TOKENS: usize = 8192;
const RETAINED_TOKENS: usize = 128 << 10;

pub(crate) struct Part {
    pub(super) free: Vec<String>,
    source: Box<str>,
    tokens: usize,
    origin: Rc<Origin>,
    pos: Position,
    remaining: Rc<Cell<usize>>,
    expr: OnceCell<Result<Expr>>,
}

pub(super) fn parse(
    source: &str,
    origin: Origin,
    file: &str,
    order: &IdentifierOrder,
) -> Result<Expr> {
    if source.len() > MAX_BYTES {
        return Err(Error::Limit);
    }
    let state = ParseState::archive(MAX_TOKENS, MAX_BYTES);
    let tokens = tokenize(source, true, &state)?;
    let origin = Rc::new(origin);
    let mut parser = Parser {
        stop: tokens.len().saturating_sub(FIELD_TOKENS),
        cursor: Some(Cursor::new(file, source)),
        origin: Some(origin.clone()),
        tokens: &tokens,
    };
    // The optional function parameters and each field parse independently
    // in bounded token windows, using the normal Nix grammar.
    let mut params = Vec::new();
    while let Some(param) = parser.parameter(params.len())? {
        if params.len() >= 62 {
            return Err(Error::Limit);
        }
        params.push(param);
    }
    if !parser.eat("{") {
        return Err(Error::Limit);
    }
    let remaining = Rc::new(Cell::new(RETAINED_TOKENS));
    let mut free_budget = RETAINED_TOKENS;
    let mut fields = Box::<Bindings>::default();
    loop {
        parser.stop = parser.tokens.len().saturating_sub(FIELD_TOKENS);
        if parser.eat("}") {
            break;
        }
        if fields.named.len() >= MAX_FIELDS {
            return Err(Error::Limit);
        }
        let pos = parser.position();
        let Name::Static(key) = parser.name(params.len())? else {
            return Err(Error::Limit);
        };
        parser.expect("=", "equals sign")?;
        let start = parser.tokens[0].offset;
        let count = parser.tokens.len();
        let part_pos = parser.position().ok_or(Error::Limit)?;
        let value = parser.expression(params.len() + 1)?;
        let end = parser.tokens[0].offset;
        let free = validate::free_names(&value)?;
        free_budget = free_budget.checked_sub(free.len()).ok_or(Error::Limit)?;
        let part = Part {
            free,
            source: source[start..end].into(),
            tokens: count - parser.tokens.len(),
            origin: origin.clone(),
            pos: part_pos,
            remaining: remaining.clone(),
            expr: OnceCell::new(),
        };
        parser.expect(";", "semicolon")?;
        fields.assign(Name::Static(key), Expr::Compact(Box::new(part)), pos)?;
    }
    if parser.tokens.len() != 1 {
        return Err(Error::Limit);
    }
    // Symbol order is fixed by the original file, never by demand order.
    order.record(&tokens, RETAINED_TOKENS)?;
    let mut result = Expr::Set {
        recursive: false,
        fields,
    };
    for param in params.into_iter().rev() {
        result = Expr::Lambda(Box::new(super::Lambda {
            param,
            body: result,
        }));
    }
    Ok(result)
}

impl Part {
    pub(crate) fn reparse_cost(&self) -> usize {
        if self.expr.get().is_some() {
            0
        } else {
            self.tokens * 128 + self.source.len()
        }
    }

    pub(crate) fn get(&self) -> Result<&Expr> {
        self.expr
            .get_or_init(|| self.reparse())
            .as_ref()
            .map_err(Clone::clone)
    }

    fn reparse(&self) -> Result<Expr> {
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(self.tokens)
                .ok_or(Error::Limit)?,
        );
        // Allow one extra lexer step for trailing whitespace before the semicolon.
        let state = ParseState::archive(self.tokens + 1, self.source.len());
        let tokens = tokenize(&self.source, true, &state)?;
        if tokens.len() != self.tokens + 1 {
            return Err(Error::Limit);
        }
        let mut parser = Parser {
            stop: 0,
            cursor: Some(Cursor::resume(&self.source, self.pos.clone())),
            origin: Some(self.origin.clone()),
            tokens: &tokens,
        };
        let expr = parser.expression(0)?;
        parser.expect("", "end of expression")?;
        Ok(expr)
    }
}
