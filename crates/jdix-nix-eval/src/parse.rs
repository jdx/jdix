#[cfg(feature = "verified-sources")]
pub(crate) mod large;
mod lexer;
mod number;
#[cfg(feature = "verified-sources")]
pub(crate) mod uses;
mod validate;
pub(crate) use validate::validate;
mod position;
#[cfg(test)]
pub(crate) use position::File;
pub(crate) use position::Position;
mod strings;
pub(crate) use strings::canonical_absolute;

use self::lexer::{Token, identifier, tokenize};
use crate::bundle::{Origin, SourcePath};
use crate::{Error, Result};
#[cfg(feature = "verified-sources")]
use std::cell::OnceCell;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

pub(crate) enum Name {
    Static(String),
    Dynamic(Expr),
}

#[derive(Default)]
pub(crate) struct Bindings {
    pub named: Named,
    pub sources: Vec<Expr>,
    pub dynamic: Vec<(Expr, Expr, Option<Position>)>,
}

/// Static bindings in key order. A B-tree takes inserts and dotted path
/// merges while a set is parsed. A finished set keeps an exactly sized
/// sorted slice instead, since most sets have a handful of fields and each
/// B-tree node reserves room for eleven.
pub(crate) struct Named(NamedRepr);

enum NamedRepr {
    Building(BTreeMap<String, Definition>),
    Frozen(Box<[(String, Definition)]>),
}

impl Default for Named {
    fn default() -> Self {
        Self(NamedRepr::Building(BTreeMap::new()))
    }
}

impl Named {
    pub fn len(&self) -> usize {
        match &self.0 {
            NamedRepr::Building(map) => map.len(),
            NamedRepr::Frozen(slice) => slice.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, name: &str) -> Option<&Definition> {
        match &self.0 {
            NamedRepr::Building(map) => map.get(name),
            NamedRepr::Frozen(slice) => slice
                .binary_search_by(|(key, _)| key.as_str().cmp(name))
                .ok()
                .map(|index| &slice[index].1),
        }
    }

    pub fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn iter(&self) -> NamedIter<'_> {
        let (map, slice) = match &self.0 {
            NamedRepr::Building(map) => (Some(map.iter()), [].iter()),
            NamedRepr::Frozen(slice) => (None, slice.iter()),
        };
        NamedIter { map, slice }
    }

    pub fn keys(&self) -> impl ExactSizeIterator<Item = &String> + Clone {
        self.iter().map(|(key, _)| key)
    }

    fn building(&mut self) -> &mut BTreeMap<String, Definition> {
        if let NamedRepr::Frozen(slice) = &mut self.0 {
            let thawed = std::mem::take(slice).into_vec().into_iter().collect();
            self.0 = NamedRepr::Building(thawed);
        }
        let NamedRepr::Building(map) = &mut self.0 else {
            unreachable!()
        };
        map
    }

    // Freeze this set and every nested set a dotted path built or merged
    // into. A merge thaws each set along its path, so a frozen set never
    // contains a set that is still building.
    fn freeze(&mut self) {
        let NamedRepr::Building(map) = &mut self.0 else {
            return;
        };
        let mut frozen: Box<[_]> = std::mem::take(map).into_iter().collect();
        for (_, (binding, _)) in frozen.iter_mut() {
            if let Binding::Value(Expr::Set { fields, .. }) = binding {
                fields.named.freeze();
            }
        }
        self.0 = NamedRepr::Frozen(frozen);
    }
}

impl IntoIterator for Named {
    type Item = (String, Definition);
    type IntoIter = std::vec::IntoIter<(String, Definition)>;

    fn into_iter(self) -> Self::IntoIter {
        match self.0 {
            NamedRepr::Building(map) => map.into_iter().collect::<Vec<_>>().into_iter(),
            NamedRepr::Frozen(slice) => slice.into_vec().into_iter(),
        }
    }
}

impl<'a> IntoIterator for &'a Named {
    type Item = (&'a String, &'a Definition);
    type IntoIter = NamedIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone)]
pub(crate) struct NamedIter<'a> {
    map: Option<std::collections::btree_map::Iter<'a, String, Definition>>,
    slice: std::slice::Iter<'a, (String, Definition)>,
}

impl<'a> Iterator for NamedIter<'a> {
    type Item = (&'a String, &'a Definition);

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.map {
            Some(map) => map.next(),
            None => self.slice.next().map(|(key, value)| (key, value)),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.map {
            Some(map) => map.size_hint(),
            None => self.slice.size_hint(),
        }
    }
}

impl ExactSizeIterator for NamedIter<'_> {}

// Unlike a set, a let expression never has dynamic keys. Freeze the map
// after combining dotted paths so lexical slots can index it directly.
pub(crate) struct Let {
    pub named: Vec<(String, Definition)>,
    pub sources: Vec<Expr>,
}

impl Let {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&String, &Definition)> + Clone {
        self.named.iter().map(|(name, def)| (name, def))
    }
}

pub(crate) type Definition = (Binding, Option<Position>);

pub(crate) enum Binding {
    Value(Expr),
    // Plain inherit reads a variable in the enclosing lexical scope.
    Outer(Expr),
    // Fields in one inherit (expr) group share a single lazy source.
    From(usize),
}

pub(crate) enum Param {
    Name(String),
    Fields {
        names: BTreeMap<String, (Option<Expr>, Option<Position>)>,
        alias: Option<String>,
        open: bool,
    },
}

pub(crate) enum Comparison {
    Equal,
    NotEqual,
    Less,
    NotLess,
}

#[derive(Clone, Copy)]
pub(crate) enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
}

// A variable's lexical address is local to this syntax tree. The fields
// store positions, never thunk IDs or values from a particular invocation.
// Checked 32-bit offsets keep Expr::Var small even with its cache populated.
#[derive(Clone, Copy)]
pub(crate) struct LexicalSlot {
    pub parents: u32,
    pub index: u32,
}

// Keep both parts behind the same allocation. Inlining the parameter
// pattern here would increase the size of every parsed expression.
pub(crate) struct Lambda {
    pub param: Param,
    pub body: Expr,
    /// Where the function starts, when its file records positions.
    #[cfg(feature = "verified-sources")]
    pub pos: Option<Position>,
    /// The attribute or let binding that directly holds this function, or
    /// the function that directly returns it.
    #[cfg(feature = "verified-sources")]
    pub name: Option<Rc<str>>,
}

#[cfg(feature = "verified-sources")]
impl Lambda {
    /// Name a function after its binding. As in Nix, `f = x: y: x` gives the
    /// inner function the same name, which they share.
    fn set_name(&mut self, name: &Rc<str>) {
        let mut lambda = self;
        while lambda.name.is_none() {
            lambda.name = Some(name.clone());
            let Expr::Lambda(inner) = &mut lambda.body else {
                break;
            };
            lambda = inner;
        }
    }
}

pub(crate) enum Expr {
    CurrentPosition(Option<Position>),
    Int(i64),
    Float(f64),
    // A lambda can return the same literal on every call. Share its immutable
    // text with the values it produces, keeping context on the values alone.
    String(Rc<str>),
    Interpolate(Vec<Expr>),
    List(Vec<Expr>),
    Concat(Vec<Expr>),
    Var(String, Cell<Option<LexicalSlot>>),
    Path(Rc<SourcePath>),
    FilesystemRoot,
    // An absolute path literal other than /., canonical as Nix stores it.
    // Inert: it names no source tree and grants no filesystem access.
    #[cfg(feature = "verified-sources")]
    AbsolutePath(Rc<str>),
    BlockedPath,
    InterpolatedPath(Vec<Expr>),
    FetchUrlPath,
    // The name inside <...>. No search path is ever configured.
    LookupPath(String),
    Let(Box<Let>, Box<Expr>),
    Set {
        recursive: bool,
        fields: Box<Bindings>,
    },
    #[cfg(feature = "verified-sources")]
    Compact(Box<large::Part>),
    Select {
        set: Box<Expr>,
        path: Vec<Name>,
        fallback: Option<Box<Expr>>,
    },
    Update(Vec<Expr>),
    HasAttr(Box<Expr>, Vec<Vec<Name>>),
    With(Box<Expr>, Box<Expr>),
    Compare {
        left: Box<Expr>,
        right: Box<Expr>,
        comparison: Comparison,
    },
    Lambda(Box<Lambda>),
    Call(Box<Expr>, Vec<Expr>),
    Arithmetic(Box<Expr>, Vec<(Arithmetic, Expr)>),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Imply(Vec<Expr>),
    Assert(Box<Expr>, Box<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
}

pub(crate) const MAX_SOURCE: usize = 1024 * 1024;
pub(crate) const MAX_TOKENS: usize = 131_072;

/// Names that Nix looks up when it evaluates an operator or `<name>`, so that
/// a lexical binding of one replaces the operator within its scope.
pub(crate) const OPERATOR_NAMES: [&str; 6] = [
    "__div",
    "__findFile",
    "__lessThan",
    "__mul",
    "__nixPath",
    "__sub",
];

#[derive(Default)]
pub(crate) struct IdentifierOrder {
    ranks: RefCell<HashMap<String, usize>>,
    operators: Cell<bool>,
}

impl IdentifierOrder {
    fn record(&self, tokens: &[Token<'_>], max_new: usize) -> Result<()> {
        let mut order = self.ranks.borrow_mut();
        let initial = order.len();
        for token in tokens {
            // Most occurrences refer to an earlier symbol. Borrow the token
            // for the common hit and allocate only on first use.
            if identifier(token.text) && !order.contains_key(token.text) {
                let next = order.len();
                order.insert(token.text.to_owned(), next);
                if order.len() - initial > max_new {
                    return Err(Error::Limit);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn rank(&self, name: &str) -> usize {
        self.ranks.borrow().get(name).copied().unwrap_or(usize::MAX)
    }

    /// Whether any file parsed so far might bind one of `OPERATOR_NAMES`.
    /// Until one does, operators need no lookup.
    pub(crate) fn redefines_operators(&self) -> bool {
        self.operators.get()
    }

    pub(crate) fn redefine_operators(&self) {
        self.operators.set(true);
    }

    fn note_operators(&self, parser: &Parser<'_>) {
        if parser.operators {
            self.redefine_operators();
        }
    }
}

pub(crate) struct ParseState {
    #[cfg(feature = "verified-sources")]
    pub(crate) large_set: bool,
    archive: bool,
    module_bytes: usize,
    remaining: Cell<usize>,
    pub(crate) order: IdentifierOrder,
    #[cfg(feature = "verified-sources")]
    pub(crate) uses: uses::Uses,
}

impl ParseState {
    pub(crate) fn archive(tokens: usize, module_bytes: usize) -> Self {
        Self {
            archive: true,
            module_bytes,
            remaining: Cell::new(tokens),
            ..Self::new()
        }
    }

    pub(crate) fn new() -> Self {
        Self {
            #[cfg(feature = "verified-sources")]
            large_set: false,
            archive: false,
            module_bytes: MAX_SOURCE,
            remaining: Cell::new(MAX_TOKENS),
            order: IdentifierOrder::default(),
            #[cfg(feature = "verified-sources")]
            uses: uses::Uses::default(),
        }
    }
}

pub(crate) fn parse(source: &str) -> Result<(Expr, IdentifierOrder)> {
    let state = ParseState::new();
    Ok((parse_file(source, None, &state)?, state.order))
}

pub(crate) fn parse_file(source: &str, origin: Option<Origin>, state: &ParseState) -> Result<Expr> {
    parse_module(source, origin, state, None)
}

pub(crate) fn parse_module(
    source: &str,
    origin: Option<Origin>,
    state: &ParseState,
    file: Option<&str>,
) -> Result<Expr> {
    let limit = if file.is_some() {
        state.module_bytes
    } else {
        MAX_SOURCE
    };
    if source.len() > limit {
        #[cfg(feature = "verified-sources")]
        if state.large_set
            && let (Some(origin), Some(file)) = (origin, file)
        {
            return large::parse(source, origin, file, &state.order, &OnceCell::new());
        }
        return Err(Error::Limit);
    }
    let tokens = tokenize(source, origin.is_some(), state)?;
    // The sentinel marking the end of a file does not consume a token.
    state
        .remaining
        .set(state.remaining.get() - (tokens.len() - 1));
    // Set equality can be reached through a dynamically selected
    // lessThan even without an operator in the source. Record identifier
    // order across all demanded files, never in source map order.
    state.order.record(&tokens, tokens.len())?;
    let origin = origin.map(Rc::new);
    let mut parser = Parser {
        #[cfg(feature = "verified-sources")]
        compact: None,
        #[cfg(feature = "verified-sources")]
        uses: origin
            .as_ref()
            .filter(|_| state.archive)
            .and_then(|origin| state.uses.record(origin)),
        stop: 0,
        tokens: &tokens,
        cursor: file
            .filter(|_| state.archive)
            .map(|name| position::Cursor::new(name, source, origin.as_ref())),
        origin,
        operators: false,
    };
    let expr = parser.expression(0)?;
    parser.expect("", "end of expression")?;
    state.order.note_operators(&parser);
    #[cfg(feature = "verified-sources")]
    state.uses.keep(parser.uses.take());
    Ok(expr)
}

struct Parser<'a> {
    // The flat sets of a large module, except while parsing their fields.
    #[cfg(feature = "verified-sources")]
    compact: Option<large::Sets<'a>>,
    // Where names are used, in a file of the user's own flake.
    #[cfg(feature = "verified-sources")]
    uses: Option<uses::Recorded>,
    // Large-set headers and fields each have a token window. Ordinary
    // parsing keeps zero tokens in reserve.
    stop: usize,
    cursor: Option<position::Cursor<'a>>,
    origin: Option<Rc<Origin>>,
    tokens: &'a [Token<'a>],
    // Whether the source names an attribute or parameter that could
    // replace an operator. An attribute path outside a scope counts too.
    operators: bool,
}

impl<'a> Parser<'a> {
    fn note_name(&mut self, name: &str) {
        self.operators |= OPERATOR_NAMES.contains(&name);
    }

    fn position(&mut self) -> Option<Position> {
        self.cursor
            .as_mut()
            .map(|cursor| cursor.at(self.tokens[0].offset))
    }

    #[cfg(feature = "verified-sources")]
    fn note_use(&mut self, place: usize, start: &Position) {
        if let Some(uses) = &mut self.uses {
            uses.push((place, start.clone()));
        }
    }

    fn peek(&self, n: usize) -> &'a str {
        if n < self.tokens.len().saturating_sub(self.stop) {
            self.tokens[n].text
        } else {
            ""
        }
    }

    fn take(&mut self) -> &'a str {
        let text = self.tokens[0].text;
        self.tokens = &self.tokens[1..];
        text
    }

    fn eat(&mut self, text: &str) -> bool {
        if self.peek(0) == text {
            self.take();
            true
        } else {
            false
        }
    }

    fn syntax(&self, expected: &'static str) -> Error {
        if self.tokens.len() <= self.stop {
            return Error::Limit;
        }
        Error::Syntax {
            offset: self.tokens[0].offset,
            expected,
        }
    }

    fn expect(&mut self, text: &str, expected: &'static str) -> Result<()> {
        if !self.eat(text) {
            return Err(self.syntax(expected));
        }
        Ok(())
    }

    fn expression(&mut self, depth: usize) -> Result<Expr> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        if self.eat("assert") {
            let test = self.expression(depth + 1)?;
            self.expect(";", "semicolon after assertion")?;
            return Ok(Expr::Assert(
                Box::new(test),
                Box::new(self.expression(depth + 1)?),
            ));
        }
        if self.eat("with") {
            let source = self.expression(depth + 1)?;
            self.expect(";", "semicolon after with scope")?;
            return Ok(Expr::With(
                Box::new(source),
                Box::new(self.expression(depth + 1)?),
            ));
        }
        if self.eat("let") {
            if self.peek(0) == "{" {
                return Err(Error::Unsupported("legacy let expression"));
            }
            let bindings = self.bindings("in", depth)?;
            debug_assert!(bindings.dynamic.is_empty());
            let fields = Box::new(Let {
                named: bindings.named.into_iter().collect(),
                sources: bindings.sources,
            });
            return Ok(Expr::Let(fields, Box::new(self.expression(depth + 1)?)));
        }
        if self.eat("if") {
            let test = self.expression(depth + 1)?;
            self.expect("then", "then")?;
            let yes = self.expression(depth + 1)?;
            self.expect("else", "else")?;
            let no = self.expression(depth + 1)?;
            return Ok(Expr::If(Box::new(test), Box::new(yes), Box::new(no)));
        }
        // Only take a position when a function may start here. The cursor
        // moves forward only, and a pattern records its own positions.
        #[cfg(feature = "verified-sources")]
        let pos = if self.cursor.is_some()
            && (self.peek(0) == "{" || matches!(self.peek(1), ":" | "@"))
        {
            self.position()
        } else {
            None
        };
        if let Some(param) = self.parameter(depth)? {
            return Ok(Expr::Lambda(Box::new(Lambda {
                param,
                body: self.expression(depth + 1)?,
                #[cfg(feature = "verified-sources")]
                pos,
                #[cfg(feature = "verified-sources")]
                name: None,
            })));
        }
        self.chain(depth, "->", Self::disjunction, Expr::Imply)
    }

    fn parameter(&mut self, depth: usize) -> Result<Option<Param>> {
        if identifier(self.peek(0)) && self.peek(1) == ":" {
            let name = self.take().to_owned();
            self.note_name(&name);
            self.take();
            return Ok(Some(Param::Name(name)));
        }
        // Distinguish a field pattern from a set before consuming its opening brace.
        let prefix = identifier(self.peek(0)) && self.peek(1) == "@";
        if prefix
            || (self.peek(0) == "{"
                && (self.peek(1) == "..."
                    || (self.peek(1) == "}" && matches!(self.peek(2), ":" | "@"))
                    || (identifier(self.peek(1)) && matches!(self.peek(2), "," | "}" | "?"))))
        {
            return self.pattern(depth, prefix).map(Some);
        }
        Ok(None)
    }

    // Keep infix runs flat so a long chain cannot exhaust the call stack
    // during parsing, validation, evaluation or drop.
    fn chain(
        &mut self,
        depth: usize,
        operator: &str,
        operand: fn(&mut Self, usize) -> Result<Expr>,
        build: fn(Vec<Expr>) -> Expr,
    ) -> Result<Expr> {
        let first = operand(self, depth)?;
        if !self.eat(operator) {
            return Ok(first);
        }
        let mut terms = vec![first, operand(self, depth)?];
        while self.eat(operator) {
            terms.push(operand(self, depth)?);
        }
        Ok(build(terms))
    }

    fn disjunction(&mut self, depth: usize) -> Result<Expr> {
        self.chain(depth, "||", Self::conjunction, Expr::Or)
    }

    fn conjunction(&mut self, depth: usize) -> Result<Expr> {
        self.chain(depth, "&&", Self::equality, Expr::And)
    }

    fn equality(&mut self, depth: usize) -> Result<Expr> {
        // Both levels are non-associative. Ordering binds more tightly.
        let left = self.ordering(depth)?;
        let comparison = match self.peek(0) {
            "==" => Comparison::Equal,
            "!=" => Comparison::NotEqual,
            _ => return Ok(left),
        };
        self.take();
        let right = self.ordering(depth)?;
        Ok(Self::compare(left, right, comparison))
    }

    fn ordering(&mut self, depth: usize) -> Result<Expr> {
        let left = self.update(depth)?;
        let op = self.peek(0);
        let comparison = match op {
            "<" | ">" => Comparison::Less,
            "<=" | ">=" => Comparison::NotLess,
            _ => return Ok(left),
        };
        self.take();
        let right = self.update(depth)?;
        // The reversal also determines which operand Nix forces first.
        Ok(if matches!(op, ">" | "<=") {
            Self::compare(right, left, comparison)
        } else {
            Self::compare(left, right, comparison)
        })
    }

    fn compare(left: Expr, right: Expr, comparison: Comparison) -> Expr {
        Expr::Compare {
            left: Box::new(left),
            right: Box::new(right),
            comparison,
        }
    }

    fn update(&mut self, depth: usize) -> Result<Expr> {
        self.chain(depth, "//", Self::add, Expr::Update)
    }

    fn add(&mut self, depth: usize) -> Result<Expr> {
        self.arithmetic(depth, Self::product, |op| match op {
            "+" => Some(Arithmetic::Add),
            "-" => Some(Arithmetic::Subtract),
            _ => None,
        })
    }

    fn product(&mut self, depth: usize) -> Result<Expr> {
        self.arithmetic(depth, Self::concat, |op| match op {
            "*" => Some(Arithmetic::Multiply),
            "/" => Some(Arithmetic::Divide),
            _ => None,
        })
    }

    // Mixed runs associate to the left. Keep them flat like other infix chains.
    fn arithmetic(
        &mut self,
        depth: usize,
        operand: fn(&mut Self, usize) -> Result<Expr>,
        operator: fn(&str) -> Option<Arithmetic>,
    ) -> Result<Expr> {
        let first = operand(self, depth)?;
        let mut rest = Vec::new();
        while let Some(op) = operator(self.peek(0)) {
            self.take();
            rest.push((op, operand(self, depth)?));
        }
        if rest.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Arithmetic(Box::new(first), rest))
        }
    }

    fn pattern(&mut self, depth: usize, prefix: bool) -> Result<Param> {
        let mut alias = if prefix {
            let name = self.take().to_owned();
            self.expect("@", "@")?;
            Some(name)
        } else {
            None
        };
        self.expect("{", "opening brace")?;
        let mut names = BTreeMap::new();
        let open = loop {
            if self.eat("...") {
                break true;
            }
            if !identifier(self.peek(0)) {
                break false;
            }
            let pos = self.position();
            let name = self.take();
            self.note_name(name);
            let default = if self.eat("?") {
                Some(self.expression(depth + 1)?)
            } else {
                None
            };
            if names.insert(name.to_owned(), (default, pos)).is_some() {
                return Err(Error::Duplicate(name.to_owned()));
            }
            if !self.eat(",") {
                break false;
            }
        };
        self.expect("}", "closing brace")?;
        if alias.is_none() && self.eat("@") {
            if !identifier(self.peek(0)) {
                return Err(self.syntax("argument name"));
            }
            alias = Some(self.take().to_owned());
        }
        if let Some(name) = &alias {
            if names.contains_key(name) {
                return Err(Error::Duplicate(name.clone()));
            }
            self.note_name(name);
        }
        self.expect(":", "colon")?;
        Ok(Param::Fields { names, open, alias })
    }

    fn concat(&mut self, depth: usize) -> Result<Expr> {
        self.chain(depth, "++", Self::presence, Expr::Concat)
    }

    fn presence(&mut self, depth: usize) -> Result<Expr> {
        let first = self.operand(depth)?;
        let mut paths = Vec::new();
        while self.eat("?") {
            paths.push(self.path(depth)?);
        }
        if paths.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::HasAttr(Box::new(first), paths))
        }
    }

    fn operand(&mut self, depth: usize) -> Result<Expr> {
        if self.eat("!") {
            // Negation takes a sum (including ++ and ?) but stops at //.
            if depth + 1 >= 64 {
                return Err(Error::Limit);
            }
            return Ok(Expr::Not(Box::new(self.add(depth + 1)?)));
        }
        if self.eat("-") {
            if depth + 1 >= 64 {
                return Err(Error::Limit);
            }
            // Bind through application and selection, but stop before ?.
            // Nix subtracts from integer zero, including for floating zero.
            let value = self.operand(depth + 1)?;
            return Ok(Expr::Arithmetic(
                Box::new(Expr::Int(0)),
                vec![(Arithmetic::Subtract, value)],
            ));
        }
        self.application(depth)
    }

    fn application(&mut self, depth: usize) -> Result<Expr> {
        let first = self.selection(depth)?;
        let mut args = Vec::new();
        loop {
            let next = self.peek(0);
            if !identifier(next)
                && !lexer::relative_path(next)
                && !lexer::absolute_path(next)
                && !lexer::uri_token(next)
                && lexer::lookup_token(next).is_none()
                && !matches!(next, "rec" | "{" | "(" | "[")
                && !next.starts_with('"')
                && !next.starts_with("''")
                && !number::starts(next.as_bytes())
            {
                break;
            }
            args.push(self.selection(depth)?);
        }
        if args.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Call(Box::new(first), args))
        }
    }

    fn selection(&mut self, depth: usize) -> Result<Expr> {
        if depth >= 64 {
            return Err(Error::Limit);
        }
        #[cfg(feature = "verified-sources")]
        let start = (self.uses.is_some()).then(|| self.position()).flatten();
        // A name in parentheses has its own position already.
        #[cfg(feature = "verified-sources")]
        let parenthesized = self.peek(0) == "(";
        let value = match self.peek(0) {
            "[" => {
                self.take();
                let mut items = Vec::new();
                while !self.eat("]") {
                    // An application or operator in a list needs parentheses.
                    items.push(self.selection(depth + 1)?);
                }
                Expr::List(items)
            }
            "(" => {
                self.take();
                let inner = self.expression(depth + 1)?;
                self.expect(")", "closing parenthesis")?;
                inner
            }
            #[cfg(feature = "verified-sources")]
            "{" if self
                .compact
                .as_ref()
                .is_some_and(|sets| sets.starts_at(self.tokens[0].offset)) =>
            {
                self.take();
                large::set(self, depth)?
            }
            "{" | "rec" => {
                let recursive = self.eat("rec");
                self.expect("{", "opening brace")?;
                Expr::Set {
                    recursive,
                    fields: self.bindings("}", depth)?,
                }
            }
            // Nix expands this token at its expression site, even under
            // a binding named __curPos. Attribute names and inherit are
            // parsed separately and still refer to ordinary names.
            "__curPos" => {
                let pos = self.position();
                self.take();
                Expr::CurrentPosition(pos)
            }
            name if identifier(name) => Expr::Var(self.take().to_owned(), Cell::default()),
            lexer::FETCH_URL => {
                self.take();
                Expr::FetchUrlPath
            }
            text if lexer::lookup_token(text).is_some() => {
                self.take();
                Expr::LookupPath(lexer::lookup_token(text).unwrap_or_default().to_owned())
            }
            text if lexer::uri_token(text) => Expr::String(Rc::from(self.take())),
            text if lexer::absolute_path(text) || lexer::relative_path(text) => {
                self.path_literal(depth)?
            }
            text if text.starts_with('"') => self.string(depth)?,
            text if text.starts_with("''") => self.indented_string(depth)?,
            text if number::starts(text.as_bytes()) => number::literal(self.take())?,
            _ => return Err(self.syntax("expression")),
        };
        #[cfg(feature = "verified-sources")]
        if let (Expr::Var(name, _), Some(start)) = (&value, &start)
            && !parenthesized
        {
            self.note_use(uses::variable(name), start);
        }
        // Without an attribute path, a following `or` is no fallback but an
        // argument, the variable of that name. It binds tighter than other
        // arguments: `f g or x` is `f (g or) x`.
        if self.eat("or") {
            let or = Expr::Var("or".to_owned(), Cell::default());
            return Ok(Expr::Call(Box::new(value), vec![or]));
        }
        if !self.eat(".") {
            return Ok(value);
        }
        let path = self.path(depth)?;
        #[cfg(feature = "verified-sources")]
        if let Some(start) = &start {
            self.note_use(uses::selection(&path), start);
        }
        // The fallback is itself a selection. Application and infix operators
        // outside parentheses apply to the result of the entire selection.
        let fallback = if self.eat("or") {
            Some(Box::new(self.selection(depth + 1)?))
        } else {
            None
        };
        Ok(Expr::Select {
            set: Box::new(value),
            path,
            fallback,
        })
    }

    fn path(&mut self, depth: usize) -> Result<Vec<Name>> {
        let mut path = vec![self.name(depth)?];
        while self.eat(".") {
            path.push(self.name(depth)?);
        }
        Ok(path)
    }

    fn name(&mut self, depth: usize) -> Result<Name> {
        if identifier(self.peek(0)) || self.peek(0) == "or" {
            let name = self.take();
            self.note_name(name);
            return Ok(Name::Static(name.to_owned()));
        }
        let expr = if self.eat("${") {
            let expr = self.expression(depth + 1)?;
            self.expect("}", "closing attribute brace")?;
            expr
        } else if self.peek(0).starts_with('"') {
            self.string(depth)?
        } else {
            return Err(self.syntax("attribute name"));
        };
        Ok(match expr {
            Expr::String(text) => {
                self.note_name(&text);
                Name::Static(text.to_string())
            }
            other => Name::Dynamic(other),
        })
    }

    fn bindings(&mut self, end: &str, depth: usize) -> Result<Box<Bindings>> {
        let mut fields = Box::<Bindings>::default();
        while !self.eat(end) {
            if self.eat("inherit") {
                let source = if self.eat("(") {
                    fields.sources.push(self.expression(depth + 1)?);
                    self.expect(")", "closing parenthesis")?;
                    Some(fields.sources.len() - 1)
                } else {
                    None
                };
                while !self.eat(";") {
                    let pos = self.position();
                    let Name::Static(name) = self.name(depth)? else {
                        return Err(Error::Unsupported("dynamic inherit name"));
                    };
                    let binding = match source {
                        Some(index) => Binding::From(index),
                        None => Binding::Outer(Expr::Var(name.clone(), Cell::default())),
                    };
                    fields.insert(name, binding, pos)?;
                }
                continue;
            }
            let pos = self.position();
            let name = self.name(depth)?;
            if end == "in" && matches!(name, Name::Dynamic(_)) {
                return Err(Error::Unsupported("dynamic let binding"));
            }
            let mut path = Vec::new();
            while self.eat(".") {
                if depth + path.len() + 2 >= 64 {
                    return Err(Error::Limit);
                }
                path.push(self.name(depth + path.len() + 1)?);
            }
            self.expect("=", "equals sign")?;
            let mut expr = self.expression(depth + path.len() + 1)?;
            self.expect(";", "semicolon")?;
            for component in path.into_iter().rev() {
                let mut nested = Box::<Bindings>::default();
                nested.assign(component, expr, pos.clone())?;
                expr = Expr::Set {
                    recursive: false,
                    fields: nested,
                };
            }
            fields.assign(name, expr, pos)?;
        }
        fields.named.freeze();
        Ok(fields)
    }
}

impl Bindings {
    fn assign(&mut self, name: Name, expr: Expr, pos: Option<Position>) -> Result<()> {
        match name {
            Name::Static(key) => self.insert(key, Binding::Value(expr), pos),
            Name::Dynamic(key) => {
                self.dynamic.push((key, expr, pos));
                Ok(())
            }
        }
    }

    // Dotted bindings and literal sets can both contribute to one subtree.
    // As in Nix 2.35, the first declaration determines that subtree's rec flag.
    fn insert(&mut self, name: String, binding: Binding, pos: Option<Position>) -> Result<()> {
        let named = self.named.building();
        let Some((existing, _)) = named.get_mut(&name) else {
            #[cfg(feature = "verified-sources")]
            let mut binding = binding;
            #[cfg(feature = "verified-sources")]
            if let Binding::Value(Expr::Lambda(lambda)) = &mut binding {
                lambda.set_name(&name.as_str().into());
            }
            named.insert(name, (binding, pos));
            return Ok(());
        };
        #[cfg(feature = "verified-sources")]
        let mut binding = binding;
        // Only two sets can merge, so nothing else spends the budget of a large
        // set's forced fields.
        #[cfg(feature = "verified-sources")]
        if let (Binding::Value(first), Binding::Value(second)) = (&mut *existing, &mut binding)
            && large::is_set(first)
            && large::is_set(second)
        {
            large::expand(first)?;
            large::expand(second)?;
        }
        let (
            Binding::Value(Expr::Set { fields, .. }),
            Binding::Value(Expr::Set { fields: more, .. }),
        ) = (existing, binding)
        else {
            return Err(Error::Duplicate(name));
        };
        let offset = fields.sources.len();
        fields.sources.extend(more.sources);
        fields.dynamic.extend(more.dynamic);
        for (key, (mut value, pos)) in more.named {
            if let Binding::From(index) = &mut value {
                *index += offset;
            }
            fields.insert(key, value, pos)?;
        }
        Ok(())
    }
}

#[test]
fn identifier_ranks_and_limits_only_count_new_names_across_files() {
    let state = ParseState::new();
    let order = &state.order;
    let record = |source: &str, limit| order.record(&tokenize(source, false, &state)?, limit);
    record("z a z a", 2).unwrap();
    record("a z a", 0).unwrap();
    record("b z c a c", 2).unwrap();
    assert_eq!(["z", "a", "b", "c"].map(|s| order.rank(s)), [0, 1, 2, 3]);
    assert_eq!(order.rank("other"), usize::MAX);
    assert_eq!(record("a other", 0), Err(Error::Limit));
}

#[test]
fn finished_sets_freeze_their_bindings_including_merged_paths() {
    fn frozen(fields: &Bindings) -> Vec<String> {
        let NamedRepr::Frozen(slice) = &fields.named.0 else {
            panic!("set still building");
        };
        assert_eq!(slice.len(), fields.named.len());
        let mut keys = Vec::new();
        for (key, (binding, _)) in slice.iter() {
            keys.push(key.clone());
            if let Binding::Value(Expr::Set { fields, .. }) = binding {
                keys.extend(frozen(fields).into_iter().map(|k| format!("{key}.{k}")));
            }
        }
        keys
    }
    // A literal set is frozen before the later dotted paths thaw it again.
    let (expr, _) = parse("{ z = 1; a = { y = 2; }; a.b.c = 3; a.b.d = 4; }").unwrap();
    let Expr::Set { fields, .. } = &expr else {
        panic!("expected a set");
    };
    assert_eq!(frozen(fields), ["a", "a.b", "a.b.c", "a.b.d", "a.y", "z"]);
    assert!(fields.named.contains_key("z"));
    assert!(fields.named.get("b").is_none());
    let (Expr::Let(fields, _), _) = parse("let a = { y = 2; }; a.b.c = 3; in a").unwrap() else {
        panic!("expected a let");
    };
    let Some((_, (Binding::Value(Expr::Set { fields, .. }), _))) = fields.named.first() else {
        panic!("expected a nested set");
    };
    assert_eq!(frozen(fields), ["b", "b.c", "y"]);
    assert!(matches!(
        parse("{ a = { y = 2; }; a.y = 3; }"),
        Err(Error::Duplicate(name)) if name == "y"
    ));
}

#[test]
fn only_names_that_could_be_bound_enable_operator_lookups() {
    let noted = |source| parse(source).unwrap().1.redefines_operators();
    for source in [
        "let x = 3; in x - 2 < 1",
        "__sub 3 2",
        "map (__sub 3) [ 1 ]",
        "\"__sub\"",
        "let sub = 1; in <foo>",
    ] {
        assert!(!noted(source), "{source}");
    }
    for source in [
        "let __sub = 1; in 1",
        "let \"__s\\ub\" = 1; in 1",
        "let inherit ({ }) __nixPath; in 1",
        "rec { a.${\"__div\"} = 1; }",
        "__mul: 1",
        "{ __lessThan }: 1",
        "{ ... }@__findFile: 1",
        "__findFile@{ ... }: 1",
    ] {
        assert!(noted(source), "{source}");
    }
}
