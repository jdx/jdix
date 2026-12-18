#[cfg(feature = "verified-sources")]
use super::builtins;
use super::{Env, Eval, Frame, Head, StringBuffer, Thunk, attributes::Access};
use crate::parse::{Comparison, Expr};
use crate::{Error, Result};

impl<'a> Eval<'a> {
    fn condition(&mut self, expr: &'a Expr, env: &Env<'a>, depth: usize) -> Result<bool> {
        let Head::Bool(value) = self.evaluate(expr, env, depth + 1)? else {
            return Err(Error::Type("boolean condition"));
        };
        Ok(value)
    }

    // Only syntactic tails reuse this frame. Calls, forced arguments,
    // conditions and non-tail operands still descend as usual. Preserve
    // the original logical nesting cap outside verified closure planning.
    pub(super) fn evaluate(
        &mut self,
        mut expr: &'a Expr,
        env: &Env<'a>,
        mut next_depth: usize,
    ) -> Result<Head<'a>> {
        #[cfg(feature = "verified-sources")]
        let count_tails = self.identities.records.is_none();
        #[cfg(not(feature = "verified-sources"))]
        let count_tails = true;
        let mut scope = None;
        loop {
            let env = scope.as_ref().unwrap_or(env);
            let depth = next_depth;
            if depth >= self.depth_limit {
                return Err(Error::Limit);
            }
            next_depth += usize::from(count_tails);
            self.charge(128)?;
            return match expr {
                #[cfg(feature = "verified-sources")]
                Expr::Compact(part) => {
                    self.charge(part.reparse_cost())?;
                    self.evaluate(part.get()?, env, depth)
                }
                Expr::Path(path) => Ok(Head::Path(path.clone())),
                #[cfg(feature = "verified-sources")]
                Expr::InterpolatedPath(parts) if self.archive_mode() => {
                    self.interpolated_path(parts, env, depth + 1)
                }
                // The same inert path as repeated dirOf above a verified input.
                // It has no tree identity and cannot grant filesystem access.
                #[cfg(feature = "verified-sources")]
                Expr::FilesystemRoot if self.archive_mode() => {
                    Ok(Head::LexicalPath("/".into(), None))
                }
                Expr::FilesystemRoot
                | Expr::BlockedPath
                | Expr::InterpolatedPath(_)
                | Expr::FetchUrlPath => Err(Error::InvalidSourcePath),
                // Nix serves <nix/...> from files built into the evaluator, so
                // those names would resolve. Every other name fails catchably,
                // because pure evaluation has no search path.
                Expr::LookupPath(name) if name == "nix" || name.starts_with("nix/") => {
                    Err(Error::Unsupported("search paths"))
                }
                Expr::LookupPath(name) => Err(Error::LookupPath(name.clone())),
                Expr::CurrentPosition(Some(pos)) => self.position_value(pos),
                Expr::CurrentPosition(None) => Ok(Head::Null),
                Expr::Int(n) => Ok(Head::Int(*n)),
                Expr::Float(n) => Ok(Head::Float(*n)),
                Expr::String(s) => {
                    self.charge(s.len())?;
                    Ok(Head::String(s.clone().into()))
                }
                Expr::Var(name, slot) => match self.variable(name, env, slot)? {
                    Some(id) => self.force(id, depth),
                    None => self.resolve_with(name, env, depth),
                },
                Expr::With(source, body) => {
                    let id = self.push(Thunk::Pending(source, env.clone()));
                    scope = Some(env.extend(Frame::With(id)));
                    expr = body;
                    continue;
                }
                Expr::Compare {
                    left,
                    right,
                    comparison,
                } => {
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
                    self.access(head, path, mode, env, depth)
                }
                Expr::Lambda(lambda) => Ok(Head::Closure(&lambda.param, &lambda.body, env.clone())),
                Expr::Call(func, args) => {
                    let mut head = self.evaluate(func, env, depth + 1)?;
                    for arg in args {
                        let id = self.push(Thunk::Pending(arg, env.clone()));
                        head = self.apply(head, id, depth)?;
                    }
                    Ok(head)
                }
                Expr::List(items) => {
                    self.charge(128 * items.len())?;
                    let ids = items
                        .iter()
                        .map(|e| self.push(Thunk::Pending(e, env.clone())))
                        .collect();
                    Ok(self.list(ids))
                }
                Expr::Concat(terms) => self.concat(terms, env, depth),
                Expr::Interpolate(parts) => {
                    let mut output = StringBuffer::default();
                    for part in parts {
                        match self.evaluate(part, env, depth + 1)? {
                            value @ (Head::String(_) | Head::ContextString(..)) => {
                                self.append_string(&mut output, value)?;
                            }
                            Head::FlakeSelf(_) => {
                                return Err(Error::Unsupported("flake self interpolation"));
                            }
                            #[cfg(feature = "verified-sources")]
                            value @ (Head::Set(_) | Head::Path(_)) if self.archive_mode() => {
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
                Expr::Arithmetic(first, rest) => {
                    let mut value = self.evaluate(first, env, depth + 1)?;
                    for (op, term) in rest {
                        let right = self.evaluate(term, env, depth + 1)?;
                        value = self.arithmetic(value, op, right, depth)?;
                    }
                    Ok(value)
                }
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

#[cfg(all(test, feature = "verified-sources"))]
#[test]
fn tails_consume_work_even_when_the_last_available_frame_is_reused() {
    let (expr, order) = crate::parse::parse("let in 1").unwrap();
    let (mut eval, env) = Eval::new(&expr, &order, false, None).unwrap();
    let last = eval.depth_limit - 1;
    assert!(matches!(
        eval.evaluate(&expr, &env, last),
        Err(Error::Limit)
    ));

    eval.identities.records = Some(Default::default());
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
