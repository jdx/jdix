//! Finding the shell words that name the store directory alone.
//!
//! A script for `sh`, `bash` or `dash` is read once, forward, with a stack of
//! the constructs the scan is inside. It knows only part of the language and
//! gives up on whatever it cannot follow: heredocs, substitutions inside
//! double quotes, and quotes or parentheses that do not balance. Such a script
//! keeps every word, as a missed word does less harm than changing part of
//! another path.

pub(crate) const DIRECTORY: &[u8] = b"/nix/store";

/// The longest interpreter line and the deepest nesting that the scan reads.
const MAX_LINE: usize = 1024;
const MAX_DEPTH: usize = 32;

/// Rename the store directory in the shell script `bytes` where it is a whole
/// word, the whole default in `${name:-…}` or `${name:+…}`, or what a quoted
/// pattern such as `s|^/nix/store/…` is anchored to, if the command runs
/// `sed` or `perl`. Returns whether anything changed.
pub(crate) fn rename(bytes: &mut [u8], store: &[u8]) -> bool {
    debug_assert_eq!(store.len(), DIRECTORY.len());
    // An error can come after any word, so read the whole script first.
    let mut words = Words::new(store);
    words.read(bytes);
    if !words.finish() {
        return false;
    }
    let mut scanner = Scanner::new();
    for at in 0..=bytes.len() {
        let found = match bytes.get(at) {
            Some(&byte) => scanner.push(byte),
            None => scanner.finish(),
        };
        if let Ok(Some(start)) = found {
            bytes[start..start + store.len()].copy_from_slice(store);
        }
    }
    true
}

/// Whether [rename] would change a script, read in pieces.
pub(crate) struct Words {
    scanner: Option<Scanner>,
    found: bool,
}

impl Words {
    pub(crate) fn new(store: &[u8]) -> Self {
        // The new directory replaces text inside words and patterns. Of these
        // characters only `.` means more in a pattern, where it matches any
        // character: `/tmp/a.bcd` also matches `/tmp/axbcd`.
        let plain = |b: &u8| b.is_ascii_alphanumeric() || b"/._-".contains(b);
        Self {
            scanner: store.iter().all(plain).then(Scanner::new),
            found: false,
        }
    }

    pub(crate) fn read(&mut self, bytes: &[u8]) {
        let Some(scanner) = &mut self.scanner else {
            return;
        };
        for &byte in bytes {
            match scanner.push(byte) {
                Ok(found) => self.found |= found.is_some(),
                Err(Unsure) => {
                    self.scanner = None;
                    return;
                }
            }
        }
    }

    pub(crate) fn finish(self) -> bool {
        self.scanner
            .and_then(|mut scanner| scanner.finish().ok())
            .is_some_and(|last| self.found || last.is_some())
    }
}

/// The scan cannot follow the script.
#[derive(Debug)]
struct Unsure;

type Found = Result<Option<usize>, Unsure>;

/// How much of [DIRECTORY] the current word is.
#[derive(Clone, Copy, PartialEq)]
enum Path {
    Empty,
    /// Its first `len` bytes, next to each other in the file.
    Part {
        start: usize,
        len: usize,
    },
    Other,
}

/// How much of `s|^/nix/store/` a quoted string at the start of a word is.
#[derive(Clone, Copy)]
enum Pattern {
    None,
    Part(usize),
    /// All of it, with the directory at this offset.
    Found(usize),
    /// The string ended, and so must the word.
    Closed(usize),
}

/// How much of `name=value` a word is. Only some shells assign with
/// `name+=value` and `name[1]=value`, so these count as names of programs.
#[derive(Clone, Copy, PartialEq)]
enum Assignment {
    /// The name so far.
    Name,
    Yes,
    No,
}

#[derive(Clone, Copy)]
struct Word {
    path: Path,
    pattern: Pattern,
    /// Whether the word began, if only with an empty string.
    started: bool,
    /// The first bytes, to recognize `case`, `=~` and the end of `find -exec`.
    head: [u8; 4],
    len: usize,
    /// Whether the last byte is an unquoted `=`, which an array can follow.
    assigns: bool,
    /// Whether the word is the target of a redirection.
    target: bool,
    /// Whether it assigns to a variable.
    assignment: Assignment,
    /// The first bytes after the last `/`, to recognize a program. One more
    /// than the longest name that matters.
    name: [u8; 9],
    name_len: usize,
    /// Whether an expansion or an escape is part of that name.
    unnamed: bool,
    /// Whether a part of the word is in quotes.
    quoted: bool,
}

impl Word {
    const NEW: Self = Self {
        path: Path::Empty,
        pattern: Pattern::None,
        started: false,
        head: [0; 4],
        len: 0,
        assigns: false,
        target: false,
        assignment: Assignment::Name,
        name: [0; 9],
        name_len: 0,
        unnamed: false,
        quoted: false,
    };

    /// The last part of the word, empty if an expansion is in it.
    fn program(&self) -> &[u8] {
        let len = if self.unnamed { 0 } else { self.name_len };
        &self.name[..len.min(self.name.len())]
    }

    /// Whether the shell can read the whole word as one of its own.
    fn is_plain(&self) -> bool {
        self.len == self.name_len && !self.quoted && !self.unnamed
    }

    /// Whether the word is the descriptor of the redirection right after it.
    fn is_descriptor(&self) -> bool {
        self.is_plain()
            && (1..=self.name.len()).contains(&self.len)
            && self.program().iter().all(u8::is_ascii_digit)
    }

    fn is(&self, text: &[u8]) -> bool {
        self.len == text.len() && self.head[..text.len()] == *text
    }

    /// A byte that stands for itself.
    fn literal(&mut self, byte: u8, at: usize, quoted: bool) {
        self.path = match self.path {
            Path::Empty if byte == DIRECTORY[0] => Path::Part { start: at, len: 1 },
            Path::Part { start, len } if at == start + len && DIRECTORY.get(len) == Some(&byte) => {
                Path::Part {
                    start,
                    len: len + 1,
                }
            }
            _ => Path::Other,
        };
        self.pattern = match self.pattern {
            Pattern::Part(0) if matches!(byte, b's' | b'm') => Pattern::Part(1),
            Pattern::Part(1) if matches!(byte, b'|' | b',' | b'#') => Pattern::Part(2),
            Pattern::Part(2) if byte == b'^' => Pattern::Part(3),
            Pattern::Part(len) if DIRECTORY.get(len.wrapping_sub(3)) == Some(&byte) => {
                Pattern::Part(len + 1)
            }
            Pattern::Part(len) if len == 3 + DIRECTORY.len() && byte == b'/' => {
                Pattern::Found(at - DIRECTORY.len())
            }
            Pattern::Found(start) => Pattern::Found(start),
            _ => Pattern::None,
        };
        self.assignment = match (self.assignment, byte) {
            (Assignment::Name, _) if quoted => Assignment::No,
            (Assignment::Name, b'=') if self.len > 0 => Assignment::Yes,
            (Assignment::Name, b'_' | b'a'..=b'z' | b'A'..=b'Z') => Assignment::Name,
            (Assignment::Name, b'0'..=b'9') if self.len > 0 => Assignment::Name,
            (Assignment::Name, _) => Assignment::No,
            (read, _) => read,
        };
        if let Some(slot) = self.head.get_mut(self.len) {
            *slot = byte;
        }
        self.len += 1;
        if byte == b'/' {
            self.name_len = 0;
            self.unnamed = false;
        } else {
            if let Some(slot) = self.name.get_mut(self.name_len) {
                *slot = byte;
            }
            self.name_len += 1;
        }
        self.started = true;
        self.assigns = byte == b'=' && !quoted;
    }

    /// Anything else in the word, such as an expansion or an escape.
    fn other(&mut self) {
        self.path = Path::Other;
        self.close_pattern();
        self.no_name();
        self.len += 1;
        // No name until the next `/`.
        self.unnamed = true;
        self.started = true;
        self.assigns = false;
    }

    /// The name of a variable is neither quoted nor expanded.
    fn no_name(&mut self) {
        if self.assignment == Assignment::Name {
            self.assignment = Assignment::No;
        }
    }

    fn close_pattern(&mut self) {
        if !matches!(self.pattern, Pattern::Found(_)) {
            self.pattern = Pattern::None;
        }
    }
}

/// What the words of a command so far say about the rest.
#[derive(Clone, Copy, PartialEq)]
struct Command {
    operands: Operands,
    find: Find,
    /// Whether the words are those of `[[ … ]]`, where operators and
    /// parentheses separate no commands.
    test: bool,
}

/// Whether the command is `find`, which can run other programs.
#[derive(Clone, Copy, PartialEq)]
enum Find {
    No,
    Yes,
    /// The words are those of a program that it runs, the last one being
    /// `{}` or not.
    Exec {
        file: bool,
    },
}

impl Command {
    const NEW: Self = Self {
        operands: Operands::Program(Before::Nothing),
        find: Find::No,
        test: false,
    };
    /// The words of an array.
    const ARRAY: Self = Self {
        operands: Operands::Text,
        find: Find::No,
        test: false,
    };

    /// The command after an operator or a parenthesis.
    fn next(self) -> Self {
        if self.test { self } else { Self::NEW }
    }

    fn read(&mut self, word: &Word) {
        let name = word.program();
        if self.test {
            self.test = !(word.is_plain() && name == b"]]");
            return;
        }
        match self.find {
            Find::Yes if word.len == word.name_len && matches!(name, b"-exec" | b"-execdir") => {
                self.find = Find::Exec { file: false };
                self.operands = Operands::Program(Before::Wrapper);
                return;
            }
            // Its own words go on after `;`, and after `{} +`.
            Find::Exec { file } if word.is(b";") || file && word.is(b"+") => {
                self.find = Find::Yes;
                self.operands = Operands::Text;
                return;
            }
            Find::Exec { .. } => {
                self.find = Find::Exec {
                    file: word.is(b"{}"),
                }
            }
            Find::No | Find::Yes => {}
        }
        // Later words are what an earlier one works on.
        let Operands::Program(before) = self.operands else {
            return;
        };
        let assigns = matches!(before, Before::Nothing | Before::Assignment);
        self.operands = match name {
            _ if assigns && word.assignment == Assignment::Yes => {
                Operands::Program(Before::Assignment)
            }
            // The shell's own words before a program.
            b"!" | b"{" | b"if" | b"then" | b"elif" | b"else" | b"while" | b"until" | b"do"
            | b"time"
                if before == Before::Nothing && word.is_plain() =>
            {
                Operands::Program(Before::Nothing)
            }
            b"[[" if before == Before::Nothing && word.is_plain() => {
                self.test = true;
                Operands::Text
            }
            b"sed" | b"gsed" | b"perl" => Operands::Patterns,
            b"find" | b"gfind" => {
                if self.find == Find::No {
                    self.find = Find::Yes;
                }
                Operands::Text
            }
            // These also take variables for the program that they run.
            b"env" | b"sudo" | b"doas" => Operands::Program(Before::Assignment),
            // Programs that run the one that the next word names. Which word
            // does after an option depends on the option, so none does then.
            b"xargs" | b"gxargs" | b"parallel" | b"command" | b"exec" | b"time" | b"nice"
            | b"nohup" | b"setsid" | b"busybox" | b"toybox" => Operands::Program(Before::Wrapper),
            _ => Operands::Text,
        }
    }
}

/// What a command does with its words.
#[derive(Clone, Copy, PartialEq)]
enum Operands {
    /// The next word names the program.
    Program(Before),
    /// One of them can be a pattern that the command runs.
    Patterns,
    /// They are data, also the name of another program.
    Text,
}

/// What comes before the name of a program.
#[derive(Clone, Copy, PartialEq)]
enum Before {
    /// The next word can still be one of the shell's own.
    Nothing,
    /// The next word can still assign to a variable.
    Assignment,
    /// Another program or command, which runs the one that the next word
    /// names.
    Wrapper,
}

/// What the scan is inside.
#[derive(Clone, Copy, PartialEq)]
enum Context {
    /// The script, or a substitution up to its `)`, with the parentheses
    /// opened in it.
    Commands(usize),
    /// The elements of `x=(…)`.
    Array,
    Single,
    Double,
    /// `$((…))`, with the parentheses still open.
    Arithmetic(usize),
    /// `${`, up to the end of the name and whether a `:` follows it.
    Name {
        any: bool,
        colon: bool,
    },
    /// The rest of `${…}`.
    Value,
}

/// What the previous byte left open.
#[derive(Clone, Copy, PartialEq)]
enum Pending {
    None,
    Escape,
    Dollar,
    /// `$(`
    Substitution,
    /// `<`
    Input,
    /// `<<`
    Heredoc,
    /// `>`
    Output,
    /// `&` after a command with or without `sed` or `perl`, which a `>` can
    /// turn into the redirection `&>`.
    Background(Command),
    /// A `(` after a word, which only a function definition allows.
    Function,
    /// A `(` that opens a subshell. After another one it can be arithmetic.
    Subshell,
    Comment,
}

struct Scanner {
    at: usize,
    /// The interpreter line, until it ends.
    line: Option<Vec<u8>>,
    /// Whether that line names `bash`.
    bash: bool,
    /// The script itself and what is open in it.
    stack: Vec<Context>,
    /// The words that hold the open substitutions, with `command`.
    outer: Vec<(Word, Command)>,
    word: Word,
    /// The words before this one in the command.
    command: Command,
    pending: Pending,
}

impl Scanner {
    fn new() -> Self {
        Self {
            at: 0,
            line: Some(Vec::new()),
            bash: false,
            stack: vec![Context::Commands(0)],
            outer: Vec::new(),
            word: Word::NEW,
            command: Command::NEW,
            pending: Pending::None,
        }
    }

    /// Read the next byte. Returns the offset of the directory in the word
    /// that the byte ends.
    fn push(&mut self, byte: u8) -> Found {
        let at = self.at;
        self.at += 1;
        if let Some(line) = &mut self.line {
            if byte != b'\n' {
                line.push(byte);
                return if line.len() > MAX_LINE {
                    Err(Unsure)
                } else {
                    Ok(None)
                };
            }
            self.bash = shell(line).ok_or(Unsure)? == b"bash";
            self.line = None;
            return Ok(None);
        }
        let context = self.context();
        let commands = matches!(context, Context::Commands(_) | Context::Array);
        let pending = std::mem::replace(&mut self.pending, Pending::None);
        match pending {
            // The shell drops an escaped newline, but the file has it, so a
            // pattern that it splits has no one place to rename.
            Pending::Escape if byte == b'\n' => {
                if matches!(self.word.pattern, Pattern::Part(_)) {
                    self.word.pattern = Pattern::None;
                }
                return Ok(None);
            }
            Pending::Escape => {
                self.word.other();
                // This alone ends `find -exec`.
                if commands && byte == b';' && self.word.len == 1 {
                    self.word.head[0] = byte;
                }
                return Ok(None);
            }
            Pending::Comment if byte != b'\n' => {
                self.pending = Pending::Comment;
                return Ok(None);
            }
            Pending::None | Pending::Comment => {}
            // Other shells run the command in the background, and what
            // follows is another one.
            Pending::Background(command) if byte == b'>' && self.bash => {
                self.command = command;
            }
            Pending::Background(_) => {}
            // An escaped newline can hide the rest of an operator.
            _ if byte == b'\\' => return Err(Unsure),
            Pending::Dollar => match byte {
                b'{' => {
                    self.enter(Context::Name {
                        any: false,
                        colon: false,
                    })?;
                    return Ok(None);
                }
                // Quotes start over in a substitution, also inside quotes.
                b'(' if !commands => return Err(Unsure),
                b'(' => {
                    self.word.other();
                    self.pending = Pending::Substitution;
                    return Ok(None);
                }
                b'\'' if commands => return Err(Unsure),
                _ => {
                    self.word.other();
                    // The names of parameters that other bytes do not begin.
                    if b"$#?!*@-".contains(&byte) {
                        return Ok(None);
                    }
                }
            },
            Pending::Substitution if byte == b'(' => {
                self.enter(Context::Arithmetic(2))?;
                return Ok(None);
            }
            Pending::Substitution => self.substitution()?,
            Pending::Input if byte == b'<' => {
                self.pending = Pending::Heredoc;
                return Ok(None);
            }
            // These end no command: `>&`, `<&` and `>|`.
            Pending::Input | Pending::Output if byte == b'&' => return Ok(None),
            Pending::Output if byte == b'|' => return Ok(None),
            Pending::Input | Pending::Output if byte == b'(' => {
                self.word.other();
                self.substitution()?;
                return Ok(None);
            }
            // `<<<` precedes a word.
            Pending::Heredoc if byte == b'<' => return Ok(None),
            Pending::Heredoc => return Err(Unsure),
            Pending::Function if byte == b')' => {
                self.word = Word::NEW;
                return Ok(None);
            }
            Pending::Function => return Err(Unsure),
            Pending::Subshell if byte == b'(' => return Err(Unsure),
            Pending::Subshell => {}
            Pending::Input | Pending::Output => {}
        }
        match self.context() {
            Context::Commands(open) => return self.command(byte, at, open),
            Context::Array => match byte {
                b'\n' => return self.end_word(),
                b')' => {
                    let found = self.end_word()?;
                    self.leave();
                    (self.word, self.command) = self.outer.pop().ok_or(Unsure)?;
                    self.word.other();
                    return Ok(found);
                }
                b'(' | b';' | b'&' | b'|' => return Err(Unsure),
                _ => return self.command(byte, at, 0),
            },
            Context::Single if byte == b'\'' => self.close_quote(),
            Context::Single => self.word.literal(byte, at, true),
            Context::Double => match byte {
                b'"' => self.close_quote(),
                b'\\' => self.pending = Pending::Escape,
                b'$' => self.pending = Pending::Dollar,
                b'`' => return Err(Unsure),
                _ => self.word.literal(byte, at, true),
            },
            Context::Arithmetic(open) => match byte {
                b'(' => self.replace(Context::Arithmetic(open + 1)),
                b')' if open == 1 => self.leave(),
                b')' => self.replace(Context::Arithmetic(open - 1)),
                b'$' => self.pending = Pending::Dollar,
                b'\'' | b'"' | b'`' | b'\\' => return Err(Unsure),
                _ => {}
            },
            Context::Name { any, colon } => self.name(byte, any, colon)?,
            Context::Value => match byte {
                b'}' => {
                    // The variable's own value comes before what follows.
                    if self.word.path == Path::Empty {
                        self.word.other();
                    }
                    self.leave();
                }
                b'$' => self.pending = Pending::Dollar,
                b'\'' | b'"' | b'`' | b'\\' => return Err(Unsure),
                _ => self.word.literal(byte, at, true),
            },
        }
        Ok(None)
    }

    /// The end of the script, which can end a word too.
    fn finish(&mut self) -> Found {
        if self.line.is_some()
            || !matches!(self.stack[..], [Context::Commands(_)])
            || !matches!(
                self.pending,
                Pending::None | Pending::Comment | Pending::Background(_)
            )
        {
            return Err(Unsure);
        }
        let found = self.end_word()?;
        // A test that nothing ends is something else.
        if self.command.test {
            return Err(Unsure);
        }
        Ok(found)
    }

    /// A byte outside quotes, with `open` parentheses around it.
    fn command(&mut self, byte: u8, at: usize, open: usize) -> Found {
        let nested = self.stack.len() > 1;
        match byte {
            b' ' | b'\t' => return self.end_word(),
            b'\n' | b';' | b'&' | b'|' => {
                let found = self.end_word();
                if byte == b'&' {
                    self.pending = Pending::Background(self.command);
                }
                self.command = self.command.next();
                return found;
            }
            b'<' | b'>' => {
                // The descriptor right before it is no word.
                if self.word.is_descriptor() {
                    self.word = Word::NEW;
                }
                let found = self.end_word();
                self.word.target = true;
                self.pending = if byte == b'<' {
                    Pending::Input
                } else {
                    Pending::Output
                };
                return found;
            }
            b'(' if self.word.started && !self.word.assigns => {
                self.pending = Pending::Function;
            }
            b'(' if self.word.started => {
                self.outer.push((self.word, self.command));
                self.word = Word::NEW;
                self.command = Command::ARRAY;
                self.enter(Context::Array)?;
            }
            b'(' => {
                self.word = Word::NEW;
                self.command = self.command.next();
                self.replace(Context::Commands(open + 1));
                self.pending = Pending::Subshell;
            }
            b')' => {
                let found = self.end_word()?;
                self.command = self.command.next();
                if nested && open == 0 {
                    self.leave();
                    (self.word, self.command) = self.outer.pop().ok_or(Unsure)?;
                } else {
                    // The script's own can also end a pattern of `case`.
                    self.replace(Context::Commands(open.saturating_sub(1)));
                }
                return Ok(found);
            }
            b'#' if !self.word.started => self.pending = Pending::Comment,
            b'\'' => self.open_quote(Context::Single)?,
            b'"' => self.open_quote(Context::Double)?,
            b'\\' => self.pending = Pending::Escape,
            b'$' => self.pending = Pending::Dollar,
            b'`' => return Err(Unsure),
            _ => self.word.literal(byte, at, false),
        }
        Ok(None)
    }

    /// A byte after `${`.
    fn name(&mut self, byte: u8, any: bool, colon: bool) -> Result<(), Unsure> {
        match byte {
            b'-' | b'+' if colon => {
                // A default is the word if nothing comes before it.
                if self.word.path != Path::Empty {
                    self.word.other();
                }
                self.word.close_pattern();
                self.word.started = true;
                self.replace(Context::Value);
            }
            b':' if any && !colon => self.replace(Context::Name { any, colon: true }),
            b'_' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' if !colon => {
                self.replace(Context::Name { any: true, colon });
            }
            b'}' => {
                self.word.other();
                self.leave();
            }
            b'\'' | b'"' | b'`' | b'\\' => return Err(Unsure),
            _ => {
                self.word.other();
                self.replace(Context::Value);
                if byte == b'$' && any {
                    self.pending = Pending::Dollar;
                }
            }
        }
        Ok(())
    }

    fn end_word(&mut self) -> Found {
        let word = std::mem::replace(&mut self.word, Word::NEW);
        // Patterns of `case` close parentheses that nothing opened, and those
        // of a regular expression are part of its word.
        let nested = self.stack.len() > 1 && self.context() != Context::Array;
        if word.is(b"=~") || word.is(b"case") && nested {
            return Err(Unsure);
        }
        // Elsewhere the same string is data, such as an operand of a test.
        let edits = self.command.operands == Operands::Patterns && !word.target;
        if word.started && !word.target {
            self.command.read(&word);
        } else if word.started
            && let Operands::Program(before @ Before::Nothing) = &mut self.command.operands
        {
            // The shell's own words do not follow a redirection.
            *before = Before::Assignment;
        }
        // Blanks can come before the target of a redirection.
        self.word.target = word.target && !word.started;
        Ok(match (word.path, word.pattern) {
            (Path::Part { start, len }, _) if len == DIRECTORY.len() => Some(start),
            (_, Pattern::Closed(start)) if edits => Some(start),
            _ => None,
        })
    }

    fn open_quote(&mut self, quote: Context) -> Result<(), Unsure> {
        self.word.pattern = if self.word.started {
            Pattern::None
        } else {
            Pattern::Part(0)
        };
        self.word.no_name();
        self.word.started = true;
        self.word.assigns = false;
        self.word.quoted = true;
        self.enter(quote)
    }

    fn close_quote(&mut self) {
        self.word.pattern = match self.word.pattern {
            Pattern::Found(start) => Pattern::Closed(start),
            _ => Pattern::None,
        };
        self.leave();
    }

    /// Read the commands of a substitution, which is part of the word.
    fn substitution(&mut self) -> Result<(), Unsure> {
        self.outer.push((self.word, self.command));
        self.word = Word::NEW;
        self.command = Command::NEW;
        self.enter(Context::Commands(0))
    }

    fn context(&self) -> Context {
        self.stack[self.stack.len() - 1]
    }

    fn replace(&mut self, context: Context) {
        let last = self.stack.len() - 1;
        self.stack[last] = context;
    }

    fn enter(&mut self, context: Context) -> Result<(), Unsure> {
        if self.stack.len() == MAX_DEPTH {
            return Err(Unsure);
        }
        self.stack.push(context);
        Ok(())
    }

    fn leave(&mut self) {
        self.stack.pop();
    }
}

/// The shell that an interpreter line names, if the scan knows its quoting.
fn shell(line: &[u8]) -> Option<&[u8]> {
    let mut words = line
        .strip_prefix(b"#!")?
        .split(|b| matches!(b, b' ' | b'\t'))
        .filter(|word| !word.is_empty())
        .map(|word| word.rsplit(|&b| b == b'/').next().unwrap_or_default());
    let mut program = words.next();
    if program == Some(b"env") {
        program = words.next();
    }
    program.filter(|name| matches!(*name, b"sh" | b"bash" | b"dash"))
}
