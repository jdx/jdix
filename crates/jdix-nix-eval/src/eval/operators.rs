//! Operators and lookup paths whose meaning a lexical binding replaces.
//!
//! Nix looks up `__sub`, `__mul`, `__div`, `__lessThan` and `__findFile` where
//! the operator appears. A `let`, `rec`, parameter or inherited name in scope
//! therefore replaces it, while `with`, an importing file and the plain
//! builtins have no effect. The replacement is an ordinary function that
//! receives both operands unevaluated.
use super::{Env, Eval, Head, Id, Thunk, variables::frames};
use crate::parse::{Arithmetic, Comparison, Expr};
use crate::{Error, Result};

impl<'a> Eval<'a> {
    /// The binding that replaces a global operator name in this scope. No
    /// scope is searched until some parsed file could bind such a name.
    pub(super) fn redefined(&mut self, name: &str, env: &Env<'a>) -> Result<Option<Id>> {
        if !self.order.redefines_operators() {
            return Ok(None);
        }
        let Some((slot, id)) = self.lexical(name, env)? else {
            return Ok(None);
        };
        // Only the outermost scope, which holds the globals, has no parent.
        let scope = frames(env).nth(slot.parents as usize);
        Ok(scope
            .is_some_and(|scope| scope.parent.is_some())
            .then_some(id))
    }

    fn call_operator(&mut self, function: Id, args: [Id; 2], depth: usize) -> Result<Head<'a>> {
        self.charge(128)?;
        let mut head = self.force(function, depth + 1)?;
        for arg in args {
            head = self.apply(head, arg, depth)?;
        }
        Ok(head)
    }

    /// Evaluate the first `count` operators of a left-associative run.
    pub(super) fn infix(
        &mut self,
        run: &'a Expr,
        count: usize,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Expr::Arithmetic(first, rest) = run else {
            unreachable!("only arithmetic runs have infix operators");
        };
        let rest = &rest[..count];
        // The last replaced operator receives everything before it lazily.
        let (mut value, done) = match self.redefined_infix(run, count, env, depth)? {
            Some(result) => result,
            None => (self.evaluate(first, env, depth + 1)?, 0),
        };
        for (op, term) in &rest[done..] {
            let right = self.evaluate(term, env, depth + 1)?;
            value = self.arithmetic(value, op, right, depth)?;
        }
        Ok(value)
    }

    /// The value of a run up to and including its last replaced operator,
    /// with the number of operators that covers.
    fn redefined_infix(
        &mut self,
        run: &'a Expr,
        count: usize,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Option<(Head<'a>, usize)>> {
        let Expr::Arithmetic(first, rest) = run else {
            return Ok(None);
        };
        if !self.order.redefines_operators() {
            return Ok(None);
        }
        // A failure in an operand can be caught, and the run tried again.
        self.charge(count)?;
        for (index, (op, term)) in rest[..count].iter().enumerate().rev() {
            let name = match op {
                Arithmetic::Add => continue,
                Arithmetic::Subtract => "__sub",
                Arithmetic::Multiply => "__mul",
                Arithmetic::Divide => "__div",
            };
            let Some(function) = self.redefined(name, env)? else {
                continue;
            };
            let left = if index == 0 {
                self.defer(first, env)
            } else {
                self.push(Thunk::Infix(run, index, env.clone()))
            };
            let right = self.defer(term, env);
            let value = self.call_operator(function, [left, right], depth)?;
            return Ok(Some((value, index + 1)));
        }
        Ok(None)
    }

    /// `<` and `>` return whatever the replacement returns. `<=` and `>=`
    /// negate the opposite comparison, so they need a boolean.
    pub(super) fn redefined_order(
        &mut self,
        comparison: &Comparison,
        left: &'a Expr,
        right: &'a Expr,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Option<Head<'a>>> {
        if matches!(comparison, Comparison::Equal | Comparison::NotEqual) {
            return Ok(None);
        }
        let Some(function) = self.redefined("__lessThan", env)? else {
            return Ok(None);
        };
        let args = [self.defer(left, env), self.defer(right, env)];
        let value = self.call_operator(function, args, depth)?;
        Ok(Some(match (comparison, value) {
            (Comparison::NotLess, Head::Bool(less)) => Head::Bool(!less),
            (Comparison::NotLess, _) => return Err(Error::Type("boolean comparison")),
            (_, value) => value,
        }))
    }

    /// `<name>` calls a replaced `__findFile` with the search path and the
    /// name. The search path is empty unless `__nixPath` is replaced too.
    /// Replacing only `__nixPath` would need Nix's own file search.
    pub(super) fn find_file(
        &mut self,
        name: &str,
        env: &Env<'a>,
        depth: usize,
    ) -> Result<Option<Head<'a>>> {
        let path = self.redefined("__nixPath", env)?;
        let Some(function) = self.redefined("__findFile", env)? else {
            return match path {
                Some(_) => Err(Error::Unsupported("redefined __nixPath")),
                None => Ok(None),
            };
        };
        self.charge(name.len())?;
        let path = path.unwrap_or_else(|| {
            let empty = self.list([].into());
            self.push(Thunk::Done(empty))
        });
        let name = self.push(Thunk::Done(Head::String(name.into())));
        self.call_operator(function, [path, name], depth).map(Some)
    }
}
