#[cfg(feature = "verified-sources")]
use super::builtins;
use super::{Env, Eval, Frame, Head, StringBuffer, Thunk, attributes::Access};
use crate::parse::{Comparison, Expr};
#[cfg(feature = "verified-sources")]
use crate::parse::{Name, uses};
use crate::{Error, Result};

impl<'a> Eval<'a> {
    fn condition(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<bool> {
        let Head::Bool(value) = self.evaluate(expr, env, depth + 1)? else {
            return Err(Error::Type("boolean condition"));
        };
        Ok(value)
    }

    // Like Nix's maybeThunk, reuse the thunk a lexically bound variable
    // already names instead of allocating one that would only alias it.
    // Forcing either yields the same value and identity, and the binding
    // cannot change. A variable only `with` can supply stays lazy.
    // A missed or failed lookup restores the budget and defers as before,
    // so an operand that is never forced cannot fail or pay twice.
    pub(super) fn defer(&mut self, expr: &'a Expr, env: &Env<'a>) -> super::Id {
        if let Expr::Var(name, slot) = expr {
            let budget = self.budget;
            if let Ok(Some(id)) = self.variable(name, env, slot) {
                return id;
            }
            self.budget = budget;
        }
        self.push(Thunk::Pending(expr, env.clone()))
    }

    // Only syntactic tails reuse this frame. Calls, forced arguments,
    // conditions and non-tail operands still descend as usual. A tail takes
    // work, but no stack and so no depth.
    pub(super) fn evaluate(
        &mut self,
        mut expr: &'a Expr,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        if depth >= self.depth_limit {
            return Err(Error::Limit);
        }
        let mut scope = None;
        loop {
            let env = scope.as_ref().unwrap_or(env);
            self.charge(128)?;
            return match expr {
                #[cfg(feature = "verified-sources")]
                Expr::Compact(part) => {
                    self.charge(part.reparse_cost())?;
                    self.evaluate(part.get()?, env, depth)
                }
                Expr::Path(path) => Ok(Head::Path(path.clone())),
                #[cfg(feature = "verified-sources")]
                Expr::InterpolatedPath(parts) if self.path_mode() => {
                    self.interpolated_path(parts, env, depth + 1)
                }
                // The same inert path as repeated dirOf above a verified input.
                // It has no tree identity and cannot grant filesystem access.
                #[cfg(feature = "verified-sources")]
                Expr::FilesystemRoot if self.path_mode() => Ok(Head::LexicalPath("/".into(), None)),
                // Nix reads an absolute literal only when a builtin or an
                // interpolation uses it, which pure evaluation forbids
                // outside the store. Text and path arithmetic remain.
                #[cfg(feature = "verified-sources")]
                Expr::AbsolutePath(path) if self.path_mode() => {
                    Ok(Head::LexicalPath(path.clone(), None))
                }
                #[cfg(feature = "verified-sources")]
                Expr::AbsolutePath(_) => Err(Error::InvalidSourcePath),
                Expr::FilesystemRoot | Expr::BlockedPath | Expr::InterpolatedPath(_) => {
                    Err(Error::InvalidSourcePath)
                }
                Expr::FetchUrlPath => match self.find_file("nix/fetchurl.nix", env, depth)? {
                    Some(value) => Ok(value),
                    None => Err(Error::InvalidSourcePath),
                },
                // Nix serves <nix/...> from files built into the evaluator, so
                // those names would resolve. Every other name fails catchably,
                // because pure evaluation has no search path.
                Expr::LookupPath(name) => match self.find_file(name, env, depth)? {
                    Some(value) => Ok(value),
                    None if name == "nix" || name.starts_with("nix/") => {
                        Err(Error::Unsupported("search paths"))
                    }
                    None => Err(Error::LookupPath(name.clone())),
                },
                Expr::CurrentPosition(Some(pos)) => self.position_value(pos),
                Expr::CurrentPosition(None) => Ok(Head::Null),
                Expr::Int(n) => Ok(Head::Int(*n)),
                Expr::Float(n) => Ok(Head::Float(*n)),
                Expr::String(s) => {
                    self.charge(s.len())?;
                    self.count_text(s.len())?;
                    Ok(Head::String(s.clone().into()))
                }
                Expr::Var(name, slot) => match self.variable(name, env, slot)? {
                    Some(id) => self.force(id, depth),
                    None => self.resolve_with(name, env, depth),
                },
                Expr::With(source, body) => {
                    let id = self.defer(source, env);
                    scope = Some(env.extend(Frame::With(id)));
                    expr = body;
                    continue;
                }
                Expr::Compare {
                    left,
                    right,
                    comparison,
                } => {
                    if let Some(value) =
                        self.redefined_order(comparison, left, right, env, depth)?
                    {
                        return Ok(value);
                    }
                    let lhs = self.evaluate(left, env, depth + 1)?;
                    let rhs = self.evaluate(right, env, depth + 1)?;
                    let result = match comparison {
                        Comparison::Equal | Comparison::NotEqual => self.equal(lhs, rhs, depth)?,
                        Comparison::Less | Comparison::NotLess => self.less(lhs, rhs, depth)?,
                    };
                    Ok(Head::Bool(
                        result != matches!(comparison, Comparison::NotEqual | Comparison::NotLess),
                    ))
                }
                Expr::Let(fields, body) => {
                    scope = Some(self.bind_let(fields, env)?);
                    expr = body;
                    continue;
                }
                Expr::Set { recursive, fields } => {
                    Ok(Head::Set(self.bind(fields, env, *recursive, depth)?))
                }
                Expr::HasAttr(set, paths) => {
                    let mut head = self.evaluate(set, env, depth + 1)?;
                    for path in paths {
                        head = self.access(head, path, Access::Presence, env, depth)?;
                    }
                    Ok(head)
                }
                Expr::Update(terms) => self.update(terms, env, depth),
                Expr::Select {
                    set,
                    path,
                    fallback,
                } => {
                    let head = self.evaluate(set, env, depth + 1)?;
                    let mode = fallback
                        .as_deref()
                        .map_or(Access::Required, Access::Fallback);
                    let value = self.access(head, path, mode, env, depth);
                    #[cfg(feature = "verified-sources")]
                    if let Err(Error::Missing(missing)) = &value
                        && path.iter().any(|name| match name {
                            Name::Static(name) => name == missing,
                            Name::Dynamic(_) => true,
                        })
                    {
                        self.locate_use(uses::selection(path));
                    }
                    value
                }
                Expr::Lambda(lambda) => Ok(Head::Closure(lambda, env.clone())),
                Expr::Call(func, args) => {
                    let mut head = self.evaluate(func, env, depth + 1)?;
                    for arg in args {
                        let id = self.defer(arg, env);
                        head = self.apply(head, id, depth)?;
                    }
                    Ok(head)
                }
                Expr::List(items) => {
                    self.charge(128 * items.len())?;
                    let ids = items.iter().map(|e| self.defer(e, env)).collect();
                    Ok(self.list(ids))
                }
                Expr::Concat(terms) => self.concat(terms, env, depth),
                Expr::Interpolate(parts) => {
                    let mut output = StringBuffer::default();
                    for part in parts {
                        match self.evaluate(part, env, depth + 1)? {
                            value @ (Head::String(_)
                            | Head::ContextString(..)
                            | Head::ByteString(..)) => {
                                self.append_string(&mut output, value)?;
                            }
                            Head::FlakeSelf(_) => {
                                return Err(Error::Unsupported("flake self interpolation"));
                            }
                            #[cfg(feature = "verified-sources")]
                            value @ (Head::Set(_) | Head::Path(_)) if self.path_mode() => {
                                self.stringify(
                                    value,
                                    &mut output,
                                    &mut Vec::new(),
                                    depth + 1,
                                    builtins::Coercion::StringOnly,
                                )?;
                            }
                            Head::Path(_) => return Err(Error::Unsupported("path interpolation")),
                            Head::Set(_) | Head::Recipe(_) => {
                                return Err(Error::Unsupported("attribute set string coercion"));
                            }
                            _ => return Err(Error::Type("string in interpolation")),
                        }
                    }
                    Ok(output.finish())
                }
                Expr::Arithmetic(_, rest) => self.infix(expr, rest.len(), env, depth),
                Expr::Not(value) => Ok(Head::Bool(!self.condition(value, env, depth)?)),
                Expr::And(terms) | Expr::Or(terms) | Expr::Imply(terms) => {
                    // In a right-associated implication any false premise makes
                    // the whole chain true. Only all-true premises need the tail.
                    let (last, prefix) =
                        terms.split_last().expect("infix expressions have operands");
                    for term in prefix {
                        let value = self.condition(term, env, depth)?;
                        match expr {
                            Expr::And(_) if !value => return Ok(Head::Bool(false)),
                            Expr::Or(_) if value => return Ok(Head::Bool(true)),
                            Expr::Imply(_) if !value => return Ok(Head::Bool(true)),
                            _ => {}
                        }
                    }
                    Ok(Head::Bool(self.condition(last, env, depth)?))
                }
                Expr::Assert(test, body) => {
                    if !self.condition(test, env, depth)? {
                        return Err(Error::AssertionFailed);
                    }
                    expr = body;
                    continue;
                }
                Expr::If(test, yes, no) => {
                    let test = self.condition(test, env, depth)?;
                    expr = if test { yes } else { no };
                    continue;
                }
            };
        }
    }
}

#[test]
fn tails_consume_work_even_when_the_last_available_frame_is_reused() {
    let (expr, order) = crate::parse::parse("let in 1").unwrap();
    let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
    let last = eval.depth_limit - 1;
    eval.budget = 255;
    assert!(matches!(
        eval.evaluate(&expr, &env, last),
        Err(Error::Limit)
    ));
    eval.budget = 256;
    assert!(matches!(eval.evaluate(&expr, &env, last), Ok(Head::Int(1))));
    assert_eq!(eval.budget, 0);
}

#[test]
fn shared_literals_still_pay_for_each_use() {
    for (source, expected) in [
        (r#""λ""#, "λ"),
        ("\"one\r\ntwo\\n\"", "one\ntwo\n"),
        ("''indented''", "indented"),
    ] {
        let (expr, order) = crate::parse::parse(source).unwrap();
        let Expr::String(text) = &expr else {
            panic!("expected a string literal");
        };
        let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
        let charge = 128 + expected.len();
        eval.budget = charge * 3 - 1;
        for _ in 0..2 {
            let Head::String(value) = eval.evaluate(&expr, &env, 0).unwrap() else {
                panic!("expected a plain string");
            };
            assert_eq!(&*value, expected);
            assert!(std::rc::Rc::ptr_eq(&value.text, text));
        }
        assert_eq!(eval.budget, charge - 1);
        assert!(matches!(eval.evaluate(&expr, &env, 0), Err(Error::Limit)));
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Eval, Head};

    fn slots(source: &str) -> usize {
        let (expr, order) = crate::parse::parse(source).unwrap();
        let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
        let start = eval.heap.len();
        let Head::List(items) = eval.evaluate(&expr, &env, 0).unwrap() else {
            panic!("expected a list");
        };
        for id in items.iter() {
            eval.force(*id, 0).unwrap();
        }
        eval.heap.len() - start
    }

    #[test]
    fn lexical_variables_pass_their_own_thunks() {
        // Two let bindings and the field a, then the call and the dynamic a.
        // The argument, the second item and the with scope all reuse x.
        let shared = slots("let x = { a = 1; }; f = y: y; in with x; [ (f x) x a ]");
        let wrapped =
            slots("let x = { a = 1; }; f = y: y; in with x // {}; [ (f (x // {})) (x // {}) a ]");
        assert_eq!(shared, 5);
        assert!(wrapped > shared);
        // A name only `with` supplies is still looked up lazily.
        assert_eq!(slots("with { a = 1; }; [ a ]"), 3);
    }

    #[test]
    fn missed_lookups_do_not_spend_the_budget() {
        // Building a list does not force its items, so a `with` name and a
        // literal cost the same, and an exhausted budget only fails when
        // an item is forced.
        let spent = |source: &str| {
            let (expr, order) = crate::parse::parse(source).unwrap();
            let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
            let before = eval.budget;
            let Head::List(_) = eval.evaluate(&expr, &env, 0).unwrap() else {
                panic!("expected a list");
            };
            before - eval.budget
        };
        assert_eq!(
            spent("with { a = 1; }; [ a a a ]"),
            spent("with { a = 1; }; [ 1 1 1 ]")
        );
    }

    #[test]
    fn shared_arguments_keep_identity_and_laziness() {
        let (expr, order) = crate::parse::parse(
            "let f = x: x; g = y: [ y ]; t = throw \"lazy\"; in [ ([ f ] == [ f ]) (builtins.length (g t)) ]",
        )
        .unwrap();
        let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
        let head = eval.evaluate(&expr, &env, 0).unwrap();
        let value = eval.materialize(head, &mut Vec::new()).unwrap();
        assert_eq!(
            value,
            crate::Value::List(vec![crate::Value::Bool(true), crate::Value::Int(1)])
        );
    }
}
