//! REQ: OPS-005, CLU-003, API-014 — TOML text is read to a bounded depth.
//!
//! A tree of tables and arrays is built, read and freed one level inside another, so its depth is
//! bounded before it is built: [`check_depth`] looks at a text through the parser's own events, so
//! that strings, comments and quoted names are read as the parser reads them. Call it before every
//! parse of a text that was not built into the program.
//!
//! With names of at most [`MAX_NAME_PARTS`] parts, and at most [`MAX_NESTING`] arrays and inline
//! tables inside one another, a tree has at most `(MAX_NESTING + 4) * MAX_NAME_PARTS` levels
//! ([`MAX_LEVELS`]): a table header gives at most two levels a part (a part can name an array of
//! tables), so does the name in front of a value under that header, and each array or inline table
//! inside gives at most one level a part of the name in it. This holds for a text with syntax
//! errors too, which the parser builds a tree from before it reports them.
//!
//! `tests/bounds.rs` handles the deepest tree the limits allow in half of the 2 MiB of stack a
//! worker thread has, in an unoptimized build; an optimized one needs much less.

use toml_parser::decoder::Encoding;
use toml_parser::parser::{EventReceiver, parse_document};
use toml_parser::{ErrorSink, Source, Span};

/// The most parts a dotted name may have (`a.b.c` has three), in a table header or in front of a
/// value. The longest the configuration has is five (`auth.oidc.provider.role.group`).
pub const MAX_NAME_PARTS: usize = 8;

/// The most arrays and inline tables that may sit inside one another. The configuration needs
/// seven at most, when the whole of it is written as one inline value.
pub const MAX_NESTING: usize = 12;

/// The most levels a tree built from a text that [`check_depth`] accepts can have.
pub const MAX_LEVELS: usize = (MAX_NESTING + 4) * MAX_NAME_PARTS;

/// Why [`check_depth`] refuses a text, and the line it stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TooDeep {
    #[error(
        "line {line}: tables are nested too deeply: a dotted name has more than {MAX_NAME_PARTS} parts"
    )]
    Name { line: usize },
    #[error("line {line}: arrays and inline tables are nested more than {MAX_NESTING} deep")]
    Value { line: usize },
}

/// Checks that `text` nests no deeper than a tree can safely be built, read and freed: names of at
/// most [`MAX_NAME_PARTS`] parts, at most [`MAX_NESTING`] arrays and inline tables inside one
/// another. Says nothing about whether the text is TOML: the parser says that.
///
/// Takes time and memory in proportion to the text.
pub fn check_depth(text: &str) -> Result<(), TooDeep> {
    let tokens = Source::new(text).lex().into_vec();
    let mut depth = Depth::default();
    parse_document(&tokens, &mut depth, &mut ());
    let Some((at, in_a_name)) = depth.refused else {
        return Ok(());
    };
    let line = 1 + text
        .as_bytes()
        .iter()
        .take(at)
        .fold(0, |n, b| n + usize::from(*b == b'\n'));
    Err(if in_a_name {
        TooDeep::Name { line }
    } else {
        TooDeep::Value { line }
    })
}

/// What the parser's events say about depth so far.
#[derive(Default)]
struct Depth {
    /// Arrays and inline tables open here.
    open: usize,
    /// Parts of the dotted name being read.
    parts: usize,
    /// A dot has been read: the next key is another part of the same name.
    dot: bool,
    /// Where a limit was first passed, and whether it is the one on names.
    refused: Option<(usize, bool)>,
}

impl Depth {
    /// An array or an inline table opens. `false` past the limit: the parser then steps over what is
    /// in it without going deeper itself.
    fn enter(&mut self, at: Span) -> bool {
        self.open += 1;
        if self.open <= MAX_NESTING {
            return true;
        }
        self.refused.get_or_insert((at.start(), false));
        false
    }

    fn leave(&mut self) {
        self.open = self.open.saturating_sub(1);
    }
}

impl EventReceiver for Depth {
    fn inline_table_open(&mut self, at: Span, _: &mut dyn ErrorSink) -> bool {
        self.enter(at)
    }

    fn inline_table_close(&mut self, _: Span, _: &mut dyn ErrorSink) {
        self.leave();
    }

    fn array_open(&mut self, at: Span, _: &mut dyn ErrorSink) -> bool {
        self.enter(at)
    }

    fn array_close(&mut self, _: Span, _: &mut dyn ErrorSink) {
        self.leave();
    }

    fn simple_key(&mut self, at: Span, _: Option<Encoding>, _: &mut dyn ErrorSink) {
        self.parts = if std::mem::take(&mut self.dot) {
            self.parts + 1
        } else {
            1
        };
        if self.parts > MAX_NAME_PARTS {
            self.refused.get_or_insert((at.start(), true));
        }
    }

    fn key_sep(&mut self, _: Span, _: &mut dyn ErrorSink) {
        self.dot = true;
    }
}
