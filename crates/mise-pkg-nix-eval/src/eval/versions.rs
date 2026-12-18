use super::{Eval, Head, Id, Thunk};
use crate::{Error, Result};
use std::cmp::Ordering;
use std::rc::Rc;

// A digit transition is always a UTF-8 boundary. Yield borrowed components
// so comparison never has to allocate or materialize a list of thunks.
fn components(text: &str) -> impl Iterator<Item = &str> {
    text.split(['.', '-']).flat_map(|mut part| {
        std::iter::from_fn(move || {
            let first = part.as_bytes().first()?;
            let end = part
                .bytes()
                .position(|b| b.is_ascii_digit() != first.is_ascii_digit())
                .unwrap_or(part.len());
            let (item, rest) = part.split_at(end);
            part = rest;
            Some(item)
        })
    })
}

// In Nix 2.36 only decimal runs fitting a signed 32-bit integer compare
// numerically. "pre" sorts before even the end of a version.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Component<'a> {
    Pre,
    End,
    Text(&'a str),
    Number(i32),
}

fn component(item: Option<&str>) -> Component<'_> {
    match item {
        None => Component::End,
        Some("pre") => Component::Pre,
        Some(text) => text
            .parse()
            .map_or(Component::Text(text), Component::Number),
    }
}

fn compare(left: &str, right: &str) -> Ordering {
    let mut left = components(left);
    let mut right = components(right);
    loop {
        let a = left.next();
        let b = right.next();
        let order = component(a).cmp(&component(b));
        if order != Ordering::Equal || a.is_none() {
            return order;
        }
    }
}

pub(super) fn split_drv_name(text: &str) -> (&str, &str) {
    // A trailing hyphen stays in the name. Both cuts border an ASCII
    // hyphen, even when the first byte of the version starts a UTF-8 run.
    let split = text
        .as_bytes()
        .windows(2)
        .position(|pair| pair[0] == b'-' && !pair[1].is_ascii_alphabetic());
    match split {
        Some(i) => (&text[..i], &text[i + 1..]),
        None => (text, ""),
    }
}

impl<'a> Eval<'a> {
    pub(super) fn compare_versions(
        &mut self,
        left: Id,
        right: Id,
        depth: usize,
    ) -> Result<Head<'a>> {
        let Head::String(left) = self.force(left, depth)? else {
            return Err(Error::Type(
                "context-free string argument to compareVersions",
            ));
        };
        let Head::String(right) = self.force(right, depth)? else {
            return Err(Error::Type(
                "context-free string argument to compareVersions",
            ));
        };
        self.charge(left.len())?;
        self.charge(right.len())?;
        Ok(Head::Int(compare(&left, &right) as i64))
    }

    pub(super) fn parse_drv_name(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(text) = self.force(arg, depth)? else {
            return Err(Error::Type("context-free string argument to parseDrvName"));
        };
        // Pay for scanning the input, copying both parts and their thunks.
        self.charge(2 * text.len() + 2 * 128)?;
        let (name, version) = split_drv_name(&text);
        Ok(Head::Set(Rc::new(
            vec![
                (
                    "name".into(),
                    self.push(Thunk::Done(Head::String(name.into()))),
                ),
                (
                    "version".into(),
                    self.push(Thunk::Done(Head::String(version.into()))),
                ),
            ]
            .into(),
        )))
    }

    pub(super) fn split_version(&mut self, arg: Id, depth: usize) -> Result<Head<'a>> {
        let Head::String(text) = self.force(arg, depth)? else {
            return Err(Error::Type("context-free string argument to splitVersion"));
        };
        self.charge(text.len())?;
        let mut ids = Vec::new();
        for item in components(&text) {
            self.charge(128 + item.len())?;
            ids.push(self.push(Thunk::Done(Head::String(item.into()))));
        }
        Ok(self.list(ids))
    }
}
