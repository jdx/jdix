use super::context::{Context, contextual};
use super::{Eval, Head, Id};
use crate::{Error, Result};
use std::rc::Rc;

impl<'a> Eval<'a> {
    pub(super) fn replace_strings(
        &mut self,
        from: Id,
        to: Id,
        input: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Head::List(from) = self.force(from, depth)? else {
            return Err(Error::Type("replaceStrings search list"));
        };
        let Head::List(to) = self.force(to, depth)? else {
            return Err(Error::Type("replaceStrings replacement list"));
        };
        if from.len() != to.len() {
            return Err(Error::Type("equal length replaceStrings lists"));
        }

        // Force every search string before the input, but leave replacement
        // thunks alone until their corresponding pattern wins a match.
        self.charge(32 * from.len())?;
        let mut patterns = Vec::with_capacity(from.len());
        for (&pattern, &replacement) in from.iter().zip(to.iter()) {
            patterns.push((self.replace_string(pattern, depth, None)?, replacement));
        }
        // Search patterns contribute no dependencies. The input and only
        // replacements actually used in the result contribute their contexts.
        let mut context = Context::new();
        let text = self.replace_string(input, depth, Some(&mut context))?;
        if patterns.is_empty() {
            return Ok(contextual(text, context));
        }

        self.charge(text.len())?;
        self.count_text(text.len())?;
        // The part of a long input that is kept is copied twice.
        self.count_second_copy(0, text.len())?;
        let mut rest = text.as_bytes();
        let mut output = Vec::new();
        'scan: loop {
            for (pattern, replacement) in &patterns {
                // Meter even failed comparisons and long common prefixes.
                self.charge(1 + pattern.len().min(rest.len()))?;
                if let Some(tail) = rest.strip_prefix(pattern.as_bytes()) {
                    let value = self.replace_string(*replacement, depth, Some(&mut context))?;
                    self.charge_append(output.len(), value.len())?;
                    output.extend_from_slice(value.as_bytes());
                    if pattern.is_empty() {
                        // An empty match also copies one input byte, and
                        // matches once more at the end of the input.
                        break;
                    }
                    rest = tail;
                    continue 'scan;
                }
            }
            let Some((&byte, tail)) = rest.split_first() else {
                break;
            };
            output.push(byte);
            rest = tail;
        }
        // Empty matches can split a multibyte code point. The evaluator's
        // strings cannot represent arbitrary bytes. Never replace them lossily.
        let result = String::from_utf8(output)
            .map_err(|_| Error::Unsupported("non-UTF-8 replaceStrings result"))?;
        Ok(contextual(result.into(), context))
    }

    fn replace_string(
        &mut self,
        id: Id,
        depth: usize,
        context: Option<&mut Context>,
    ) -> Result<Rc<str>> {
        match self.force(id, depth)? {
            Head::String(text) => Ok(text.text),
            Head::ContextString(text, deps) => {
                if let Some(context) = context {
                    self.merge_context(context, &deps)?;
                }
                Ok(text)
            }
            Head::ByteString(..) => Err(Error::Unsupported("non-UTF-8 string")),
            _ => Err(Error::Type("replaceStrings string argument")),
        }
    }
}
