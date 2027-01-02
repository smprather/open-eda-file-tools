//! Netlist text without comments and blank lines, for content hashing.
//!
//! Equal results must mean equal netlists, while an extra difference only
//! costs a cache miss. Anything that might not be a comment therefore stays
//! exactly as written: control-block commands, protected text, backslash
//! joins, and delimiters that could start a value.

use crate::dialect::{Dialect, DialectKind, get_dialect};
use crate::parser::{first_line_ending, inline_comment_start, may_hold_separator};
use crate::segments::segments;
use crate::starts_with_ci;

/// How a simulator reads the file. It takes line 1 of the top deck as the
/// title, whatever that line holds; an included file has no title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceRole {
    Deck,
    Include,
}

/// Significant lines of `input`, each ending in `\n`, with full-line and
/// inline comments removed under the dialect of each `simulator lang=`
/// section.
///
/// Two removals leave a trace, because they can change the meaning of the
/// next line: a comment or blank line in the title position of a deck becomes
/// an empty line, and comments before a `+` continuation become one `*` line
/// (they sever it in [`crate::parser::logical_line_spans`]).
pub fn significant_text(input: &str, fallback: DialectKind, role: SourceRole) -> String {
    let mut text = Significant {
        out: String::with_capacity(input.len()),
        state: State::Code,
        title: role == SourceRole::Deck,
        joined: false,
        severed: false,
    };
    for section in segments(input, fallback) {
        let dialect = get_dialect(section.dialect);
        if let Some(header) = section.header {
            text.line(header, dialect.as_ref());
        }
        text.body(section.body, dialect.as_ref());
    }
    text.out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    Control,
    /// `.protect` ... `.unprotect`
    Protected,
    /// `//pragma protect begin` ... `//pragma protect end`
    PragmaProtected,
}

struct Significant {
    out: String,
    state: State,
    /// The next line is the title line of a deck.
    title: bool,
    /// The previous line ended in a backslash, so this one belongs to it.
    joined: bool,
    /// Comments were dropped since the last line kept.
    severed: bool,
}

impl Significant {
    fn body(&mut self, body: &str, dialect: &dyn Dialect) {
        let mut pos = 0;
        let mut blocks = dialect.is_spectre();
        while pos < body.len() {
            let end = line_end(body, pos);
            let line = trim_terminator(&body[pos..end]);
            if blocks
                && self.state == State::Code
                && !self.title
                && !self.joined
                && let Some(open) = block_comment_start(line, dialect)
            {
                if let Some(close) = body[pos + open + 2..].find("*/") {
                    pos = self.block(body, pos, open, pos + open + 2 + close + 2);
                    continue;
                }
                // Nothing closes this or any later block in the section.
                blocks = false;
            }
            self.line(line, dialect);
            pos = end;
        }
    }

    /// Drop a block comment that fills whole lines or ends a single line.
    /// Returns the start of the line after it.
    fn block(&mut self, body: &str, start: usize, open: usize, close: usize) -> usize {
        let end = line_end(body, close);
        let code = body[start..start + open].trim_end();
        let one_line = line_end(body, start) == end;
        if body[close..end].trim().is_empty()
            && (code.is_empty() || (one_line && !is_unfinished(code)))
        {
            self.code_or_comment(code);
        } else {
            for line in body[start..end].split_inclusive('\n') {
                self.keep(trim_terminator(line));
            }
            self.joined = body[start..end].trim_end().ends_with('\\');
        }
        end
    }

    fn line(&mut self, line: &str, dialect: &dyn Dialect) {
        let title = std::mem::take(&mut self.title);
        let trimmed = line.trim();
        let joins = trimmed.ends_with('\\');
        let verbatim = std::mem::replace(&mut self.joined, joins) || joins;
        // Only these bytes open a block or a comment that has a meaning.
        let marked = matches!(trimmed.as_bytes().first(), Some(b'.' | b'*' | b'/'));

        match self.state {
            State::Protected => {
                if starts_with_ci(trimmed, ".unprot") {
                    self.state = State::Code;
                }
                return self.keep(line);
            }
            State::PragmaProtected => {
                if pragma_protect(trimmed).is_some_and(|word| starts_with_ci(word, "end")) {
                    self.state = State::Code;
                }
                return self.keep(line);
            }
            State::Control => {
                // `$name` and `;` can be command text here, so only the
                // comment form shared by every SPICE dialect is removed.
                if closes_control(trimmed) {
                    self.state = State::Code;
                } else if !verbatim && trimmed.is_empty() {
                    return;
                } else if !verbatim
                    && trimmed.starts_with('*')
                    && !has_meaning(trimmed)
                    && !has_inner_line_ending(line)
                {
                    self.severed = true;
                    return;
                }
                return self.keep(line);
            }
            State::Code => {}
        }

        if marked {
            if starts_with_ci(trimmed, ".prot") {
                self.state = State::Protected;
            } else if command_word(trimmed).eq_ignore_ascii_case(".control") {
                self.state = State::Control;
            } else if pragma_protect(trimmed).is_some_and(|word| starts_with_ci(word, "begin")) {
                self.state = State::PragmaProtected;
            }
        }

        if verbatim || (marked && has_meaning(trimmed)) {
            return self.keep(line);
        }
        let code = if trimmed.is_empty() || dialect.is_comment_line(trimmed) {
            ""
        } else if title {
            line
        } else {
            match inline_comment_start(line, dialect) {
                Some(start) => {
                    let code = line[..start].trim_end();
                    if is_unfinished(code) {
                        self.joined = code.ends_with('\\');
                        line
                    } else {
                        code
                    }
                }
                None => line,
            }
        };
        if code.len() != line.len() && has_inner_line_ending(line) {
            self.keep(line);
        } else if title && code.is_empty() {
            self.keep("");
        } else if trimmed.is_empty() {
            // Blank lines never sever a continuation.
        } else {
            self.code_or_comment(code);
        }
    }

    fn code_or_comment(&mut self, code: &str) {
        if code.trim().is_empty() {
            self.severed = true;
        } else {
            self.keep(code);
        }
    }

    fn keep(&mut self, line: &str) {
        if std::mem::take(&mut self.severed) && line.trim_start().starts_with('+') {
            self.out.push_str("*\n");
        }
        self.out.push_str(line);
        self.out.push('\n');
    }
}

fn line_end(text: &str, from: usize) -> usize {
    text[from..]
        .find('\n')
        .map_or(text.len(), |index| from + index + 1)
}

fn trim_terminator(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Whether some simulator could break this line in two. Nothing is removed
/// from such a line, since the comment may end at the separator.
fn has_inner_line_ending(line: &str) -> bool {
    may_hold_separator(line.as_bytes()) && first_line_ending(line.as_bytes()).is_some()
}

/// First word of a card, without a comment attached to it.
fn command_word(trimmed: &str) -> &str {
    let word = trimmed.split_ascii_whitespace().next().unwrap_or("");
    let end = word.find(';').unwrap_or(word.len());
    let end = word.find("//").map_or(end, |slashes| slashes.min(end));
    &word[..end]
}

/// `.endc`, or a bare `endc` followed by nothing but a comment.
fn closes_control(trimmed: &str) -> bool {
    let word = command_word(trimmed);
    if word.eq_ignore_ascii_case(".endc") {
        return true;
    }
    let rest = trimmed[word.len()..].trim_start();
    word.eq_ignore_ascii_case("endc")
        && (rest.is_empty() || rest.starts_with([';', '$']) || rest.starts_with("//"))
}

/// Comment text that simulators act on: ngspice runs `*# command`, and
/// reliability and encryption tools hide their input behind comment markers.
fn has_meaning(trimmed: &str) -> bool {
    if let Some(command) = trimmed.strip_prefix("*#") {
        return !command.trim().is_empty() && !command.starts_with('#');
    }
    starts_with_ci(trimmed, "*relxpert:")
        || starts_with_ci(trimmed, "*ultrasim:")
        || pragma(trimmed).is_some()
}

fn pragma(trimmed: &str) -> Option<&str> {
    let text = trimmed
        .strip_prefix("//")
        .or_else(|| trimmed.strip_prefix('*'))?
        .trim_start();
    starts_with_ci(text, "pragma").then(|| text["pragma".len()..].trim_start())
}

/// The word after `pragma protect`, such as `begin_protected`.
fn pragma_protect(trimmed: &str) -> Option<&str> {
    let text = pragma(trimmed)?;
    starts_with_ci(text, "protect").then(|| text["protect".len()..].trim_start())
}

/// Whether the code before a comment delimiter still expects an operand. The
/// delimiter may then start a value: `.include $PDK/x`, `.param a=$b`.
fn is_unfinished(code: &str) -> bool {
    if code.ends_with(['=', ',', '\\']) {
        return true;
    }
    let word = code.trim_start();
    if word.contains(char::is_whitespace) {
        return false;
    }
    let name = word.trim_start_matches('.').to_ascii_lowercase();
    name.contains("inc") || matches!(name.as_str(), "lib" | "hdl" | "vec")
}

/// Offset of a `/*` that no quote or earlier comment hides.
fn block_comment_start(line: &str, dialect: &dyn Dialect) -> Option<usize> {
    if !line.contains("/*") || dialect.is_comment_line(line.trim_start()) {
        return None;
    }
    let limit = inline_comment_start(line, dialect).unwrap_or(line.len());
    let bytes = line.as_bytes();
    let mut quote = None;
    for (index, &byte) in bytes[..limit].iter().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'"' | b'\'') => quote = Some(byte),
            None if byte == b'/'
                && bytes.get(index + 1) == Some(&b'*')
                && (index == 0 || bytes[index - 1].is_ascii_whitespace()) =>
            {
                return Some(index);
            }
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use DialectKind::{Hspice, Ngspice, Spectre};

    fn include(input: &str, dialect: DialectKind) -> String {
        significant_text(input, dialect, SourceRole::Include)
    }

    fn deck(input: &str) -> String {
        significant_text(input, Ngspice, SourceRole::Deck)
    }

    #[track_caller]
    fn kept(input: &str, dialect: DialectKind) {
        assert_eq!(include(input, dialect), input);
    }

    #[test]
    fn drops_comment_and_blank_lines_per_dialect() {
        assert_eq!(
            include("* a\n\n  \t\n$ b\n  ; c\n// d\nR1 a b 1\n", Ngspice),
            "R1 a b 1\n"
        );
        assert_eq!(include("* a\n$ b\nR1 a b 1", Hspice), "R1 a b 1\n");
        assert_eq!(
            include("// a\n* b\nr (a b) r1\n\n", Spectre),
            "r (a b) r1\n"
        );
    }

    #[test]
    fn strips_inline_comments_by_dialect_outside_quotes() {
        assert_eq!(include("R1 a b 1 ; x\n", Ngspice), "R1 a b 1\n");
        assert_eq!(include("R1 a b 1 $ x\n", Hspice), "R1 a b 1\n");
        assert_eq!(include("r (a b) r1 // x\n", Spectre), "r (a b) r1\n");
        kept("R1 a b 1 ; x\n", Hspice);
        kept("R1 a b 1 $ x\n", Ngspice);
        kept(".include 'a $ b'\n", Hspice);
        kept("include \"a // b\"\n", Spectre);
    }

    #[test]
    fn dialect_follows_simulator_lang_sections() {
        assert_eq!(
            include(
                "r (a b) r1 ; x\nsimulator lang=spice // s\nR1 a b 1 ; x\n",
                Spectre
            ),
            "r (a b) r1 ; x\nsimulator lang=spice\nR1 a b 1\n"
        );
    }

    #[test]
    fn line_terminators_do_not_matter() {
        assert_eq!(
            include("* a\r\nR1 a b 1 ; x\r\nC1 a 0 1p\r\n", Ngspice),
            "R1 a b 1\nC1 a 0 1p\n"
        );
        // A lone CR is not a line break to every simulator: do not guess.
        assert_eq!(include("* a\rR1 a b 1\n", Ngspice), "* a\rR1 a b 1\n");
    }

    #[test]
    fn deck_title_keeps_its_place() {
        assert_eq!(deck("* title\n* x\nR1 a b 1\n"), "\nR1 a b 1\n");
        assert_eq!(deck("\nR1 a b 1\n"), "\nR1 a b 1\n");
        assert_eq!(
            deck("my deck ; v1\n* x\nR1 a b 1\n"),
            "my deck ; v1\nR1 a b 1\n"
        );
        assert_eq!(deck(""), "");
    }

    #[test]
    fn comment_between_continuations_stays_visible() {
        let reworded = include("R1 a b\n* y\n* z\n+ 1\n", Ngspice);
        assert_eq!(include("R1 a b\n* x\n+ 1\n", Ngspice), reworded);
        assert_ne!(include("R1 a b\n+ 1\n", Ngspice), reworded);
        assert_eq!(include("R1 a b\n\n+ 1 ; x\n", Ngspice), "R1 a b\n+ 1\n");
    }

    #[test]
    fn backslash_joins_are_left_alone() {
        kept("r (a b) \\\n\nr2 (a b) r1\n", Spectre);
        kept("r (a b) \\\n// x\n r1\n", Spectre);
        kept("// x \\\nr (a b) r1\n", Spectre);
        kept("r (a b) \\ // x\n\nr1\n", Spectre);
    }

    #[test]
    fn control_blocks_lose_only_full_line_comments() {
        assert_eq!(
            include(
                ".control\n* x\n\necho $a ; b // c\n$cmd\n.endc\n* y\nR1 a b 1 ; z\n",
                Ngspice
            ),
            ".control\necho $a ; b // c\n$cmd\n.endc\nR1 a b 1\n"
        );
        assert_eq!(
            include(".CONTROL\n$cmd\nendc ; x\n$ y\nR1 a b 1\n", Hspice),
            ".CONTROL\n$cmd\nendc ; x\nR1 a b 1\n"
        );
    }

    #[test]
    fn protected_text_is_opaque() {
        kept(".prot\n* ab\n\n$cd ef\n.unprot\n", Hspice);
        kept(
            "//pragma protect begin_protected\n//ab\n\n* cd\n//pragma protect end_protected\n",
            Spectre,
        );
        assert_eq!(
            include(".protect\n* ab\n.unprotect\n* x\n", Hspice),
            ".protect\n* ab\n.unprotect\n"
        );
        kept("// pragma protect begin\n* never closed\n", Spectre);
    }

    #[test]
    fn comments_with_simulator_meaning_are_kept() {
        kept("*# run\n", Ngspice);
        kept("*relxpert: .age 10y\n", Spectre);
        assert_eq!(include("*####\n* # x\n", Ngspice), "");
    }

    #[test]
    fn delimiters_that_may_be_values_are_kept() {
        kept(".include $PDK/models.sp\n", Hspice);
        kept(".lib $PDK/models.lib TT\n", Hspice);
        kept(".inc //server/models.sp\n", Ngspice);
        kept(".param a=$b\n", Hspice);
        assert_eq!(include(".lib 'a' TT $ x\n", Hspice), ".lib 'a' TT\n");
    }

    #[test]
    fn spectre_block_comments() {
        assert_eq!(
            include(
                "/* a\n * b\ninclude \"x\"\n*/\nr (a b) r1 /* c */\n",
                Spectre
            ),
            "r (a b) r1\n"
        );
        // Ambiguous placements and unterminated blocks stay as written.
        kept("r (a b) /* c */ r1\n", Spectre);
        kept("r (a b) r1 /* c\n* d\n*/ r2\n", Spectre);
        kept("/* never closed\nr (a b) r1\n", Spectre);
        kept("save \"/net/*\"\nsave \"x*/\"\n", Spectre);
        kept("R1 a b 1 /* c */\n", Ngspice);
        // A `/*` inside another comment does not open a block.
        assert_eq!(
            include("// x /* y\nr (a b) r1\n// z */\n", Spectre),
            "r (a b) r1\n"
        );
    }

    /// Every short sequence of these lines must keep its statements.
    #[test]
    fn statements_survive_for_every_line_order() {
        use crate::ir::Stmt;
        use crate::parser::{logical_line_spans, parse_logical_line};

        fn statements(text: &str, dialect: DialectKind) -> Vec<String> {
            let grammar = get_dialect(dialect);
            logical_line_spans(text, grammar.as_ref())
                .iter()
                .filter_map(|(_, _, line)| {
                    let mut stmt = parse_logical_line(line, grammar.as_ref());
                    match &mut stmt {
                        Stmt::Blank | Stmt::Comment(_) => return None,
                        Stmt::Verbatim(_) => {}
                        Stmt::Directive(d) => d.inline_comment = None,
                        Stmt::Instance(i) => i.inline_comment = None,
                        Stmt::Subckt(s) => s.inline_comment = None,
                    }
                    Some(format!("{stmt:?}"))
                })
                .collect()
        }

        let lines = [
            "",
            "* c",
            "// c",
            "$ c",
            "R1 a b 1",
            "R2 a b 1 ; c",
            "R3 a b 1 $ c",
            "R4 a b 1 // c",
            "+ w=1 ; c",
            "+ l=1",
            "R5 a b \\",
            ".include $x",
            ".param q='a ; b' r=$c",
        ];
        let count = lines.len();
        for dialect in [Hspice, Ngspice, Spectre] {
            for code in 0..count.pow(4) {
                let text: String = (0..4)
                    .map(|place| lines[code / count.pow(place) % count])
                    .flat_map(|line| [line, "\n"])
                    .collect();
                let bare = include(&text, dialect);
                assert_eq!(
                    statements(&bare, dialect),
                    statements(&text, dialect),
                    "{dialect:?}: {text:?} -> {bare:?}"
                );
                assert_eq!(include(&bare, dialect), bare, "{dialect:?}: {text:?}");
            }
        }
    }
}
