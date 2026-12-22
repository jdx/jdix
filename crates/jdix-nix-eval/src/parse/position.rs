use std::rc::Rc;

#[derive(Clone)]
pub(crate) struct Position {
    pub file: Rc<str>,
    pub line: u32,
    pub column: u32,
}

// The parser consumes tokens in order. Scan only the intervening source
// bytes, including whitespace and comments, once per imported module.
pub(super) struct Cursor<'a> {
    source: &'a [u8],
    offset: usize,
    position: Position,
}

impl<'a> Cursor<'a> {
    pub(super) fn new(file: &str, source: &'a str) -> Self {
        Self {
            source: source.as_bytes(),
            offset: 0,
            position: Position {
                file: file.into(),
                line: 1,
                column: 1,
            },
        }
    }

    #[cfg(feature = "verified-sources")]
    pub(super) fn resume(source: &'a str, position: Position) -> Self {
        Self {
            source: source.as_bytes(),
            offset: 0,
            position,
        }
    }

    #[cfg(feature = "verified-sources")]
    pub(super) fn file(&self) -> Rc<str> {
        self.position.file.clone()
    }

    pub(super) fn at(&mut self, offset: usize) -> Position {
        for index in self.offset..offset {
            match self.source[index] {
                b'\n' if index > 0 && self.source[index - 1] == b'\r' => (),
                b'\n' | b'\r' => {
                    self.position.line += 1;
                    self.position.column = 1;
                }
                _ => self.position.column += 1,
            }
        }
        self.offset = offset;
        self.position.clone()
    }
}
