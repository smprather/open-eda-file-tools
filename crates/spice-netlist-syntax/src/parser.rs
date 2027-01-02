use crate::dialect::Dialect;
use crate::ir::{Directive, File, Instance, Param, Stmt, Subckt, SubcktSyntax};
use std::borrow::Cow;
use std::sync::Arc;

pub fn parse_str(input: &str, dialect: Arc<dyn Dialect>) -> File<'_> {
    parse_str_impl(input, dialect, false).0
}

/// Like `parse_str`, but also returns the physical 0-based line span
/// (`start..=end`) of every statement, in emission order: a `.subckt`
/// contributes its header span, then its body statements' spans, then the
/// `.ends` line's span. Continuation lines fold into their parent's span.
/// Used by the formatter's `fmt: off/on/skip` rewrite pass.
pub fn parse_str_spanned<'a>(
    input: &'a str,
    dialect: Arc<dyn Dialect>,
) -> (File<'a>, Vec<(usize, usize)>) {
    parse_str_impl(input, dialect, true)
}

fn parse_str_impl<'a>(
    input: &'a str,
    dialect: Arc<dyn Dialect>,
    record_spans: bool,
) -> (File<'a>, Vec<(usize, usize)>) {
    let secs = crate::segments::segments(input, dialect.kind());
    if secs.len() == 1 && secs[0].header.is_none() {
        return parse_single_section(input, dialect.as_ref(), 0, record_spans);
    }

    let mut stmts: Vec<Stmt> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for sec in &secs {
        if let Some(header) = sec.header {
            let header_dialect = crate::dialect::get_dialect(sec.dialect);
            stmts.push(parse_logical_line(header, header_dialect.as_ref()));
            if record_spans {
                let line = sec.line_offset.saturating_sub(1);
                spans.push((line, line));
            }
        }
        if sec.body.is_empty() {
            continue;
        }
        let sec_dialect = crate::dialect::get_dialect(sec.dialect);
        let (mut file, mut sec_spans) = parse_single_section(
            sec.body,
            sec_dialect.as_ref(),
            sec.line_offset,
            record_spans,
        );
        stmts.append(&mut file.stmts);
        spans.append(&mut sec_spans);
    }
    (File::new(stmts), spans)
}

fn parse_single_section<'a>(
    input: &'a str,
    dialect: &dyn Dialect,
    line_offset: usize,
    record_spans: bool,
) -> (File<'a>, Vec<(usize, usize)>) {
    let logical = logical_line_spans(input, dialect);
    let mut stmts: Vec<Stmt> = Vec::with_capacity(logical.len());
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut stack: Vec<Subckt> = Vec::new();

    for (start, end, line) in &logical {
        if record_spans {
            spans.push(if *start == usize::MAX {
                (*start, *end)
            } else {
                (*start + line_offset, *end + line_offset)
            });
        }
        // Statements borrow their token text from the input. A logical line
        // assembled from continuations is owned by the span table, so a
        // statement parsed from one must be deep-copied to outlive it —
        // cheap, since continuations are rare next to plain lines.
        let stmt = match line {
            Cow::Borrowed(s) => parse_logical_line(s, dialect),
            Cow::Owned(s) => parse_logical_line(s, dialect).into_owned(),
        };
        match stmt {
            Stmt::Subckt(s) => {
                stack.push(s);
                continue;
            }
            Stmt::Directive(d) if d.name.eq_ignore_ascii_case("ends") => {
                if let Some(mut sub) = stack.pop() {
                    // Simulators close a subckt on any `.ends`; carry a
                    // mismatching name so the formatter emits it verbatim
                    // and the linter can warn.
                    if let Some(ends_name) = d.args.first()
                        && !ends_name.is_empty()
                        && !ends_name.eq_ignore_ascii_case(&sub.name)
                    {
                        sub.ends_name = Some(ends_name.clone());
                    }
                    let stmt = Stmt::Subckt(sub);
                    if let Some(parent) = stack.last_mut() {
                        parent.body.push(stmt);
                    } else {
                        stmts.push(stmt);
                    }
                    continue;
                } else {
                    stmts.push(Stmt::Directive(d));
                    continue;
                }
            }
            stmt => {
                if let Some(top) = stack.last_mut() {
                    top.body.push(stmt);
                } else {
                    stmts.push(stmt);
                }
            }
        }
    }

    while let Some(sub) = stack.pop() {
        if let Some(parent) = stack.last_mut() {
            parent.body.push(Stmt::Subckt(sub));
        } else {
            stmts.push(Stmt::Subckt(sub));
        }
        if record_spans {
            // A subckt closed by EOF has no `.ends` line: push a sentinel
            // span so every emitted node still occupies exactly one span slot.
            spans.push((usize::MAX, usize::MAX));
        }
    }

    (File::new(stmts), spans)
}

/// Logical lines as `(start_line, end_line_inclusive, text)` spans, 0-based
/// physical line numbers. Continuation lines merge into the preceding
/// statement and extend its span: a leading `+` line attaches to its parent,
/// and a line ending in `\` joins the following physical line (Spectre's
/// continuation style). Inline comments are stripped per physical line
/// before joining, so a comment on the parent line cannot swallow continued
/// tokens; any comment is carried alongside the joined text.
///
/// Blank lines are transparent, but a comment severs attachment: commenting
/// out a statement must not silently re-attach its continuations to an
/// unrelated element above (data corruption). An unattached continuation is
/// kept verbatim — it is not a parse error and the linter flags it
/// (`orphan-continuation`).
///
/// Span text borrows from `input`; only a line that actually absorbs a
/// continuation or trailing backslash is copied (the rare case), so large
/// decks parse without a per-line `String` allocation. Only the latest
/// statement can still grow, so it alone carries joining state, and its text
/// grows in place: a port list can span thousands of continuation lines.
pub fn logical_line_spans<'a>(
    input: &'a str,
    dialect: &dyn Dialect,
) -> Vec<(usize, usize, Cow<'a, str>)> {
    let cont = dialect.continuation_char();
    let delim = dialect.inline_comment_delim();
    let mut out: Vec<(usize, usize, Cow<'a, str>)> = Vec::new();
    let mut parent: Option<Parent<'a>> = None;
    // The previous physical line ended in a backslash, so this one joins it.
    let mut backslash = false;

    for (lineno, line) in physical_lines(input).enumerate() {
        let raw = line.trim_end_matches(LINE_ENDINGS);
        let trimmed = raw.trim_start();
        let comment_line = dialect.is_comment_line(trimmed);
        let continued = trimmed.starts_with(cont) && !comment_line;

        if (backslash || continued)
            && let Some(parent) = &mut parent
        {
            let (code, comment) = if comment_line {
                ("", None)
            } else {
                split_inline_comment(raw, dialect)
            };
            let code = code.trim();
            let piece = code.strip_prefix(cont).unwrap_or(code);
            backslash = parent.join(piece, comment, dialect);
            out[parent.index].1 = lineno;
            continue;
        }

        // A comment or a trailing backslash needs a closer look. The common
        // card has neither and is only split if a continuation joins it.
        let mut code = None;
        let mut comment = None;
        let mut is_comment = comment_line;
        if !comment_line && !continued {
            let leading_comment =
                trimmed.starts_with("//") || delim.is_some_and(|delim| trimmed.starts_with(delim));
            if leading_comment || contains_either(raw.as_bytes(), b'\\', b'\\') {
                let (before, after) = split_inline_comment(raw, dialect);
                is_comment = after.is_some() && before.trim().is_empty();
                code = strip_trailing_backslash(before).map(str::to_string);
                comment = after;
                backslash = code.is_some();
            }
        }
        // Blank lines leave the statement above open; anything else ends it.
        if !trimmed.is_empty() {
            let next = (!is_comment).then_some(Parent {
                index: out.len(),
                raw,
                code,
                comment,
            });
            if let Some(done) = std::mem::replace(&mut parent, next) {
                done.finish(&mut out);
            }
        }
        out.push((lineno, lineno, Cow::Borrowed(raw)));
    }
    if let Some(done) = parent {
        done.finish(&mut out);
    }
    out
}

/// The statement that the next continuation joins.
struct Parent<'a> {
    index: usize,
    raw: &'a str,
    /// Joined code without comments; `None` while `raw` stands unchanged.
    code: Option<String>,
    /// First inline comment among the joined lines, once `code` is set.
    comment: Option<&'a str>,
}

impl<'a> Parent<'a> {
    /// Append one continuation. Returns whether it ends in a backslash.
    fn join(&mut self, piece: &str, comment: Option<&'a str>, dialect: &dyn Dialect) -> bool {
        let code = self.code.get_or_insert_with(|| {
            let (code, comment) = split_inline_comment(self.raw, dialect);
            self.comment = comment;
            code.trim_end().to_string()
        });
        let before = strip_trailing_backslash(piece);
        let piece = before.unwrap_or(piece).trim();
        if !piece.is_empty() {
            if !code.is_empty() {
                code.push(' ');
            }
            code.push_str(piece);
        }
        self.comment = self.comment.or(comment);
        before.is_some()
    }

    fn finish(self, out: &mut [(usize, usize, Cow<'a, str>)]) {
        let Some(mut text) = self.code else {
            return;
        };
        if let Some(comment) = self.comment {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(comment);
        }
        out[self.index].2 = Cow::Owned(text);
    }
}

/// Code and trimmed inline comment of one physical line.
fn split_inline_comment<'a>(raw: &'a str, dialect: &dyn Dialect) -> (&'a str, Option<&'a str>) {
    match inline_comment_start(raw, dialect) {
        Some(start) => (&raw[..start], Some(raw[start..].trim())),
        None => (raw, None),
    }
}

fn strip_trailing_backslash(code: &str) -> Option<&str> {
    Some(code.trim_end().strip_suffix('\\')?.trim_end())
}

const LINE_ENDINGS: [char; 10] = [
    '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
];

/// Whether any byte could begin a separator, with false positives. Vectorized
/// like [`contains_either`].
pub(crate) fn may_hold_separator(bytes: &[u8]) -> bool {
    bytes.iter().fold(false, |found, &b| {
        found | ((b < b' ') & (b != b'\t')) | (b == 0xc2) | (b == 0xe2)
    })
}

/// Byte range of the first separator in [`LINE_ENDINGS`], taking `\r\n` as one.
/// Works on UTF-8 bytes: every line of every deck passes through here.
pub(crate) fn first_line_ending(bytes: &[u8]) -> Option<(usize, usize)> {
    /// Bytes that are, or in UTF-8 may begin, a separator.
    const LEAD: [bool; 256] = {
        let mut lead = [false; 256];
        let bytes = b"\n\r\x0b\x0c\x1c\x1d\x1e\xc2\xe2";
        let mut index = 0;
        while index < bytes.len() {
            lead[bytes[index] as usize] = true;
            index += 1;
        }
        lead
    };
    let mut from = 0;
    loop {
        let start = from + bytes[from..].iter().position(|&b| LEAD[b as usize])?;
        let rest = &bytes[start..];
        let length = match rest[0] {
            b'\r' if rest.get(1) == Some(&b'\n') => 2,
            0xc2 if rest.get(1) == Some(&0x85) => 2,
            0xe2 if matches!(rest.get(1..3), Some([0x80, 0xa8 | 0xa9])) => 3,
            0xc2 | 0xe2 => {
                from = start + 1;
                continue;
            }
            _ => 1,
        };
        return Some((start, start + length));
    }
}

/// Physical source lines, including their original line endings. The boundaries
/// match Python's `str.splitlines(keepends=True)`.
pub fn physical_lines(mut input: &str) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if input.is_empty() {
            return None;
        }
        let end = first_line_ending(input.as_bytes()).map_or(input.len(), |(_, end)| end);
        let (line, rest) = input.split_at(end);
        input = rest;
        Some(line)
    })
}

fn strip_keyword_ci<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    if s.len() < keyword.len()
        || !s.as_bytes()[..keyword.len()].eq_ignore_ascii_case(keyword.as_bytes())
    {
        return None;
    }
    let rest = &s[keyword.len()..];
    if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

/// Remainder after a `.subckt`, `subckt`, or `inline subckt` header keyword.
fn subckt_header_rest(line: &str) -> Option<&str> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix('.') {
        return strip_keyword_ci(rest, "subckt");
    }
    if let Some(after_inline) = strip_keyword_ci(line, "inline")
        && let Some(after_subckt) = strip_keyword_ci(after_inline, "subckt")
    {
        return Some(after_subckt);
    }
    strip_keyword_ci(line, "subckt")
}

/// Remainder after a `.ends` or bare `ends` keyword.
fn ends_rest(line: &str) -> Option<&str> {
    let line = line.trim();
    if let Some(rest) = line.strip_prefix('.') {
        return strip_keyword_ci(rest, "ends");
    }
    strip_keyword_ci(line, "ends")
}

/// Strip one enclosing pair of Spectre port-list parentheses:
/// `(A Y VDD VSS)` tokenizes as `(A`, `Y`, `VDD`, `VSS)`, and
/// `( A Y VDD VSS )` leaves bare `(`/`)` tokens.
fn clean_port_tokens<'a>(tokens: &[&'a str]) -> Vec<Cow<'a, str>> {
    let mut slices: Vec<&'a str> = tokens.to_vec();
    if let Some(first) = slices.iter().position(|tok| tok.starts_with('(')) {
        if let Some(stripped) = slices[first].strip_prefix('(') {
            slices[first] = stripped;
        }
        if let Some(last) = (first..slices.len()).find(|&i| slices[i].ends_with(')'))
            && let Some(stripped) = slices[last].strip_suffix(')')
        {
            slices[last] = stripped;
        }
        slices.retain(|tok| !tok.is_empty());
    }
    slices.into_iter().map(Cow::Borrowed).collect()
}

/// All `.subckt`/`subckt`/`inline subckt` definitions in the file as
/// `(name, 0-based start line)`.
pub fn subckt_definitions(input: &str, dialect: &dyn Dialect) -> Vec<(String, usize)> {
    let mut defs = Vec::new();
    for (start, _, line) in logical_line_spans(input, dialect) {
        let trimmed = line.trim();
        if trimmed.is_empty() || dialect.is_comment_line(trimmed) {
            continue;
        }
        let Some(rest) = subckt_header_rest(trimmed) else {
            continue;
        };
        let tokens = tokenize(rest);
        if let Some(name) = tokens.first() {
            defs.push((name.to_string(), start));
        }
    }
    defs
}

/// If the logical line covering 0-based `line` is a subckt instantiation
/// (SPICE X instance or Spectre device), return its master name.
pub fn subckt_ref_at_line(input: &str, line: usize, dialect: &dyn Dialect) -> Option<String> {
    let (_, _, text) = logical_line_spans(input, dialect)
        .into_iter()
        .find(|(s, e, _)| line >= *s && line <= *e)?;
    match parse_logical_line(&text, dialect) {
        Stmt::Instance(inst) if dialect.is_spectre() || inst.name.starts_with(['X', 'x']) => {
            inst.model_or_value.map(|c| c.into_owned())
        }
        _ => None,
    }
}

/// Reject ordinary device cards before tokenization. File parameters on
/// Spectre sources and named analyses still go through the full grammar.
pub fn dependency_candidate(line: &str, dialect: &dyn Dialect) -> bool {
    if line.starts_with('.') {
        return true;
    }
    if dialect.is_comment_line(line) {
        return false;
    }
    let first = line.split_ascii_whitespace().next().unwrap_or("");
    if !dialect.is_spectre() {
        let end = [first.find("//"), first.find(';')]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(first.len());
        let command = &first[..end];
        return command.eq_ignore_ascii_case("pre_osdi") || command.eq_ignore_ascii_case("endc");
    }
    crate::spectre::file_keyword(first)
        || matches!(first, "section" | "endsection")
        || (line.contains('=')
            && (line.contains("file") || line.contains("readic") || line.contains("readns")))
}

/// Netlist paths in source order. AHDL and DSPF inputs are separate
/// languages, so the subcircuit walker must not parse them as netlists.
pub fn include_paths(input: &str, dialect: &dyn Dialect) -> Vec<String> {
    logical_line_spans(input, dialect)
        .into_iter()
        .filter_map(|(_, _, line)| include_path(line.trim(), dialect))
        .collect()
}

fn include_path(line: &str, dialect: &dyn Dialect) -> Option<String> {
    let rest = line.strip_prefix(dialect.directive_prefix());
    let candidate = match rest {
        Some(body) => {
            let word = body.split_ascii_whitespace().next()?;
            ["include", "inc", "lib"]
                .iter()
                .any(|kw| word.eq_ignore_ascii_case(kw))
        }
        None => dialect.is_spectre() && line.split_ascii_whitespace().next() == Some("include"),
    };
    if candidate && let Stmt::Directive(dir) = parse_logical_line(line, dialect) {
        if dir.name.eq_ignore_ascii_case("lib") && dir.args.len() == 1 {
            return None; // Library section definition, not a path.
        }
        let path = dir.args.first()?.trim_matches(['"', '\'']);
        if !path.is_empty() {
            return Some(path.to_string());
        }
    }
    None
}

/// One pass collecting both `.subckt`/`subckt` definitions (lowercased name,
/// port count) and `.include`/`.inc`/`.lib` paths, fully parsing only
/// candidate lines. Cheaper than `subckt_definitions` + `include_paths` when
/// both are needed (the linter's include walk).
pub fn scan_subckt_defs_and_includes(
    input: &str,
    dialect: &dyn Dialect,
) -> (Vec<(String, usize)>, Vec<String>) {
    let mut defs = Vec::new();
    let mut incs = Vec::new();
    for (_, _, line) in logical_line_spans(input, dialect) {
        let trimmed = line.trim();
        if trimmed.is_empty() || dialect.is_comment_line(trimmed) {
            continue;
        }
        if subckt_header_rest(trimmed).is_some() {
            if let Stmt::Subckt(s) = parse_logical_line(trimmed, dialect)
                && !s.name.is_empty()
            {
                defs.push((s.name.to_ascii_lowercase(), s.ports.len()));
            }
            continue;
        }
        if let Some(path) = include_path(trimmed, dialect) {
            incs.push(path);
        }
    }
    (defs, incs)
}

pub fn parse_logical_line<'a>(line: &'a str, dialect: &dyn Dialect) -> Stmt<'a> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Stmt::Blank;
    }
    if dialect.is_comment_line(trimmed) {
        return Stmt::Comment(Cow::Borrowed(trimmed));
    }

    let (code, inline_comment) = match inline_comment_start(line, dialect) {
        Some(i) => (&line[..i], Some(Cow::Borrowed(line[i..].trim()))),
        None => (line, None),
    };

    let code_trim = code.trim();
    if code_trim.is_empty() {
        if let Some(c) = inline_comment {
            return Stmt::Comment(c);
        }
        return Stmt::Blank;
    }

    // Only `.`, `subckt`, `inline` and `ends` can open these statements; the
    // first byte spares device cards the keyword comparisons.
    let keyword = matches!(
        code_trim.as_bytes()[0].to_ascii_lowercase(),
        b'.' | b's' | b'i' | b'e'
    );
    if keyword && subckt_header_rest(code_trim).is_some() {
        return parse_subckt(code_trim, inline_comment);
    }
    if keyword && let Some(rest) = ends_rest(code_trim) {
        let args = tokenize(rest).into_iter().map(Cow::Borrowed).collect();
        return Stmt::Directive(Directive {
            label: None,
            spectre_source: None,
            name: Cow::Borrowed("ends"),
            args,
            params: Vec::new(),
            inline_comment,
        });
    }
    if code_trim.starts_with('.') {
        return parse_directive(code_trim, inline_comment);
    }

    if dialect.is_spectre() {
        return crate::spectre::parse_statement(code_trim, inline_comment);
    }
    parse_instance(code_trim, inline_comment)
}

/// Testing every byte without an early exit lets the compiler vectorize the
/// rejection of the common card, which has no comment, quote or backslash.
fn contains_either(bytes: &[u8], a: u8, b: u8) -> bool {
    bytes
        .iter()
        .fold(false, |found, &byte| found | (byte == a) | (byte == b))
}

/// Whether `delim` or `//` occurs at all; hierarchical names hold single
/// slashes. Vectorized like [`contains_either`].
fn may_hold_comment(bytes: &[u8], delim: u8) -> bool {
    let next = bytes.get(1..).unwrap_or_default();
    bytes.last() == Some(&delim)
        || bytes.iter().zip(next).fold(false, |found, (&a, &b)| {
            found | (a == delim) | ((a == b'/') & (b == b'/'))
        })
}

/// Byte offset where the inline comment starts, if the line has one.
///
/// `//` is accepted under every dialect (Spectre's comment marker, also
/// tolerated by SPICE decks that embed Spectre snippets); the dialect's own
/// delimiter keeps its existing quoting/adjacency rules.
pub fn inline_comment_start(line: &str, dialect: &dyn Dialect) -> Option<usize> {
    // `//` is handled for every dialect, so `/` is not a delimiter of its own.
    let delim = dialect
        .inline_comment_delim()
        .filter(|&delim| delim != '/')
        .map(|delim| delim as u8);
    let bytes = line.as_bytes();
    if !may_hold_comment(bytes, delim.unwrap_or(0)) {
        return None;
    }
    let starts_comment = |i: usize| {
        let b = bytes[i];
        if b != b'/' && Some(b) != delim {
            return false;
        }
        let prev_ok = i == 0
            || matches!(bytes[i - 1] as char, c if c.is_whitespace() || c == '=' || c == ',');
        if b == b'/' {
            return prev_ok && bytes.get(i + 1) == Some(&b'/');
        }
        // `$` (HSPICE) and `;` (ngspice/LTspice) only start a comment when
        // preceded by whitespace/`=`/`,`/start-of-line or followed by
        // whitespace/end-of-line — otherwise they are inside a node name
        // like `net;1` or a value like `a;b`.
        prev_ok || i + 1 >= bytes.len() || (bytes[i + 1] as char).is_whitespace()
    };
    let mut i = 0;
    while i < bytes.len() {
        // Skip whole blocks, then look at single bytes up to the next one.
        // Extracted netlists end every resistor in a long `$` tail of
        // coordinates: the search ends at the first `$`, so quotes and `//`
        // are only looked for before it.
        let end = match bytes[i..].first_chunk::<BLOCK>() {
            Some(block) if !may_open(block, delim) => {
                i += BLOCK - 1;
                continue;
            }
            Some(_) => i + BLOCK - 1,
            None => {
                if let Some(block) = bytes.last_chunk::<BLOCK>()
                    && !may_open(block, delim)
                {
                    return None;
                }
                bytes.len()
            }
        };
        while i < end {
            if matches!(bytes[i], b'\'' | b'"') {
                return comment_after_quote(bytes, i, delim, starts_comment);
            }
            if starts_comment(i) {
                return Some(i);
            }
            i += 1;
        }
    }
    None
}

/// Block length of the comment search. Blocks overlap by one byte, so a `//`
/// across a boundary is seen whole.
const BLOCK: usize = 17;

/// Whether the block holds a quote, `delim` or `//`. The fixed length lets the
/// compiler test all bytes at once.
fn may_open(block: &[u8; BLOCK], delim: Option<u8>) -> bool {
    let delim = delim.unwrap_or(b'"');
    let mut found = false;
    for i in 0..BLOCK - 1 {
        let (a, b) = (block[i], block[i + 1]);
        found |= (a == delim) | (a == b'\'') | (a == b'"') | ((a == b'/') & (b == b'/'));
    }
    let last = block[BLOCK - 1];
    found | (last == delim) | (last == b'\'') | (last == b'"')
}

/// The rest of the search once a quote opens at `from`.
fn comment_after_quote(
    bytes: &[u8],
    from: usize,
    delim: Option<u8>,
    starts_comment: impl Fn(usize) -> bool,
) -> Option<usize> {
    if !may_hold_comment(&bytes[from..], delim.unwrap_or(0)) {
        return None;
    }
    let mut quote = None;
    for (i, &b) in bytes.iter().enumerate().skip(from) {
        match quote {
            Some(open) if b == open => quote = None,
            Some(_) => {}
            None if matches!(b, b'\'' | b'"') => quote = Some(b),
            None if starts_comment(i) => return Some(i),
            None => {}
        }
    }
    None
}

fn parse_directive<'a>(line: &'a str, inline_comment: Option<Cow<'a, str>>) -> Stmt<'a> {
    let inner = line[1..].trim();
    let mut tokens = tokenize(inner);
    if tokens.is_empty() {
        return Stmt::Directive(Directive {
            label: None,
            spectre_source: None,
            name: Cow::Borrowed(""),
            args: Vec::new(),
            params: Vec::new(),
            inline_comment,
        });
    }
    let name = tokens.remove(0);
    let (args, params) = split_args_params(tokens);
    Stmt::Directive(Directive {
        label: None,
        spectre_source: None,
        name: Cow::Borrowed(name),
        args,
        params,
        inline_comment,
    })
}

fn parse_subckt<'a>(line: &'a str, inline_comment: Option<Cow<'a, str>>) -> Stmt<'a> {
    let trimmed = line.trim();
    let syntax = if trimmed.starts_with('.') {
        SubcktSyntax::Spice
    } else {
        SubcktSyntax::Spectre
    };
    let inline = syntax == SubcktSyntax::Spectre
        && strip_keyword_ci(trimmed, "inline")
            .is_some_and(|rest| strip_keyword_ci(rest, "subckt").is_some());
    let inner = subckt_header_rest(trimmed).unwrap_or(trimmed);
    let mut tokens = tokenize(inner);
    if tokens.is_empty() {
        return Stmt::Subckt(Subckt {
            name: Cow::Borrowed(""),
            ports: Vec::new(),
            params: Vec::new(),
            body: Vec::new(),
            inline_comment,
            ends_name: None,
            ends_raw: None,
            syntax,
            inline,
            parenthesized_ports: false,
        });
    }
    let name = tokens.remove(0);
    let (ports, params, parenthesized_ports) = if syntax == SubcktSyntax::Spectre {
        crate::spectre::ports_and_params(inner[name.len()..].trim_start())
    } else {
        let param_start = find_param_start(&tokens).unwrap_or(tokens.len());
        let port_tokens = &tokens[..param_start];
        let parens = port_tokens.first().is_some_and(|tok| tok.starts_with('('));
        let (_, params) = split_args_params(tokens[param_start..].to_vec());
        (clean_port_tokens(port_tokens), params, parens)
    };
    Stmt::Subckt(Subckt {
        name: Cow::Borrowed(name),
        ports,
        params,
        body: Vec::new(),
        inline_comment,
        ends_name: None,
        ends_raw: None,
        syntax,
        inline,
        parenthesized_ports,
    })
}

fn parse_instance<'a>(line: &'a str, inline_comment: Option<Cow<'a, str>>) -> Stmt<'a> {
    let tokens = tokenize(line);
    if tokens.is_empty() {
        return Stmt::Blank;
    }
    let name = tokens[0];
    let etype = name
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or(' ');
    let rest = &tokens[1..];
    let param_start = find_param_start(rest).unwrap_or(rest.len());
    let positional: Vec<Cow<'a, str>> = rest[..param_start]
        .iter()
        .map(|&token| Cow::Borrowed(token))
        .collect();

    if matches!(etype, 'R' | 'C' | 'L') && rest.len() >= 2 {
        let nodes = vec![Cow::Borrowed(rest[0]), Cow::Borrowed(rest[1])];
        let tail = &rest[2..];
        // Spectre writes `R1 (a b) resistor r=1k` — after tokenization the
        // paren node list lands in a single token "(a b)". Keep the model
        // name when the tail starts with a non-param token.
        let etype_str = match etype {
            'R' => "R",
            'C' => "C",
            _ => "L",
        };
        let (model_or_value, params) = parse_tail_params(tail, etype_str);
        return Stmt::Instance(Instance {
            parenthesized_nodes: false,
            name: Cow::Borrowed(name),
            positional,
            nodes,
            model_or_value,
            params,
            inline_comment,
        });
    }

    if etype == 'X' {
        let param_start = find_param_start(rest).unwrap_or(rest.len());
        let (nodes_and_model, param_part) = rest.split_at(param_start);
        let (nodes, model) = if nodes_and_model.len() >= 2 {
            let m = nodes_and_model.last().map(|&s| Cow::Borrowed(s));
            let n = nodes_and_model[..nodes_and_model.len() - 1]
                .iter()
                .map(|&s| Cow::Borrowed(s))
                .collect();
            (n, m)
        } else if nodes_and_model.len() == 1 {
            (Vec::new(), Some(Cow::Borrowed(nodes_and_model[0])))
        } else {
            (Vec::new(), None)
        };
        let (_, params) = split_args_params(param_part.to_vec());
        return Stmt::Instance(Instance {
            parenthesized_nodes: false,
            name: Cow::Borrowed(name),
            positional,
            nodes,
            model_or_value: model,
            params,
            inline_comment,
        });
    }

    if name.starts_with('.') {
        return Stmt::Instance(Instance {
            parenthesized_nodes: false,
            name: Cow::Borrowed(name),
            positional,
            nodes: Vec::new(),
            model_or_value: None,
            params: Vec::new(),
            inline_comment,
        });
    }

    let node_count = element_node_count(etype);
    let (nodes, tail): (Vec<Cow<'a, str>>, &[&'a str]) = match node_count {
        Some(n) if rest.len() > n => (
            rest[..n].iter().map(|&s| Cow::Borrowed(s)).collect(),
            &rest[n..],
        ),
        _ => {
            let param_start = find_param_start(rest).unwrap_or(rest.len());
            (
                rest[..param_start.min(rest.len())]
                    .iter()
                    .map(|&s| Cow::Borrowed(s))
                    .collect(),
                &rest[param_start.min(rest.len())..],
            )
        }
    };

    let (model_or_value, params) = if tail.is_empty() {
        (None, Vec::new())
    } else if tail[0].contains('=') || tail[0] == "=" || (tail.len() > 1 && tail[1] == "=") {
        let (_, p) = split_args_params(tail.to_vec());
        (None, p)
    } else {
        // Positional value tail (e.g. `V1 a 0 DC {vssr}`): keep every token;
        // tokens after the first become valueless params, which round-trip
        // through the formatter unchanged.
        let m = Some(Cow::Borrowed(tail[0]));
        let p = tail[1..]
            .iter()
            .map(|&t| Param {
                key: Cow::Borrowed(t),
                value: Cow::Borrowed(""),
            })
            .collect();
        (m, p)
    };

    let nodes = if !nodes.is_empty() && nodes.iter().any(|n| n.contains('=')) {
        Vec::new()
    } else {
        nodes
    };

    Stmt::Instance(Instance {
        parenthesized_nodes: false,
        name: Cow::Borrowed(name),
        positional,
        nodes,
        model_or_value,
        params,
        inline_comment,
    })
}

fn parse_tail_params<'a>(tail: &[&'a str], etype: &str) -> (Option<Cow<'a, str>>, Vec<Param<'a>>) {
    if tail.is_empty() {
        return (None, Vec::new());
    }
    // `R1 a b = 10k` / `R1 a b =` — a bare "=" tail is a value with an empty
    // key; keep it as the value rather than dropping it (or worse, dropping
    // the whole line's value). Strip leading "=" tokens and re-process so
    // `= 10k` becomes the value and `= 10k tc=1` keeps both.
    if tail[0] == "=" {
        let rest = &tail[1..];
        if rest.is_empty() {
            return (None, Vec::new());
        }
        return parse_tail_params(rest, etype);
    }
    let has_eq = tail.iter().any(|t| *t == "=" || t.contains('='));
    if has_eq {
        let is_first_val =
            !tail[0].contains('=') && tail[0] != "=" && !(tail.len() > 1 && tail[1] == "=");
        if is_first_val {
            let first = tail[0];
            if first.eq_ignore_ascii_case(etype) && tail.len() > 1 {
                let (_, params) = split_args_params(tail[1..].to_vec());
                return (Some(Cow::Borrowed(first)), params);
            }
            let has_param_eq = tail[1..].iter().any(|t| *t == "=" || t.contains('='));
            if has_param_eq {
                // The leading positional token is the model/value (`resistor`
                // in `R1 a b resistor r=1k`); keep it and treat the rest as
                // params. The special case `R1 a b r=5` (no model name, the
                // param key *is* the canonical param) has first == tail's
                // param key, handled below.
                let (_, params) = split_args_params(tail[1..].to_vec());
                return (Some(Cow::Borrowed(first)), params);
            }
        }
        let (_, params) = split_args_params(tail.to_vec());
        if params.len() == 1 && params[0].key.eq_ignore_ascii_case(etype) {
            return (Some(params[0].value.clone()), Vec::new());
        }
        if !params.is_empty() && params[0].key.eq_ignore_ascii_case(etype) {
            return (Some(params[0].value.clone()), params[1..].to_vec());
        }
        return (None, params);
    }
    if tail.len() == 1 {
        return (Some(Cow::Borrowed(tail[0])), Vec::new());
    }
    (Some(Cow::Borrowed(tail[0])), Vec::new())
}

fn split_args_params<'a>(tokens: Vec<&'a str>) -> (Vec<Cow<'a, str>>, Vec<Param<'a>>) {
    let mut args: Vec<Cow<'a, str>> = Vec::new();
    let mut params: Vec<Param<'a>> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "=" {
            // Standalone "=" re-attaches the previous positional arg as a
            // param key; a dangling trailing "=" yields an empty value, which
            // is still better than silently discarding the token.
            if let Some(prev) = args.pop() {
                if i + 1 < tokens.len() && tokens[i + 1] != "=" {
                    i += 1;
                    let value = tokens[i].trim();
                    params.push(Param {
                        key: prev,
                        value: Cow::Borrowed(value),
                    });
                } else {
                    params.push(Param {
                        key: prev,
                        value: Cow::Borrowed(""),
                    });
                }
            }
            i += 1;
            continue;
        }
        if tok.contains('=') {
            let (k, v) = tok.split_once('=').unwrap();
            let key = k.trim();
            let mut value = v.trim();
            if value.is_empty()
                && i + 1 < tokens.len()
                && tokens[i + 1] != "="
                && !tokens[i + 1].contains('=')
            {
                i += 1;
                value = tokens[i].trim();
            }
            if key.is_empty() {
                if let Some(prev) = args.pop() {
                    params.push(Param {
                        key: prev,
                        value: Cow::Borrowed(value),
                    });
                }
            } else {
                params.push(Param {
                    key: Cow::Borrowed(key),
                    value: Cow::Borrowed(value),
                });
            }
            i += 1;
            continue;
        }
        if !params.is_empty() {
            if i + 1 < tokens.len() && tokens[i + 1] == "=" {
                let val = if i + 2 < tokens.len() {
                    tokens[i + 2]
                } else {
                    ""
                };
                params.push(Param {
                    key: Cow::Borrowed(tok),
                    value: Cow::Borrowed(val.trim()),
                });
                i += 3;
                continue;
            }
            if i + 1 < tokens.len() && tokens[i + 1].contains('=') {
                args.push(Cow::Borrowed(tok));
                i += 1;
                continue;
            }
            params.push(Param {
                key: Cow::Borrowed(tok),
                value: Cow::Borrowed(""),
            });
            i += 1;
            continue;
        }
        if i + 1 < tokens.len() && tokens[i + 1] == "=" {
            let val = if i + 2 < tokens.len() {
                tokens[i + 2]
            } else {
                ""
            };
            params.push(Param {
                key: Cow::Borrowed(tok),
                value: Cow::Borrowed(val.trim()),
            });
            i += 3;
            continue;
        }
        args.push(Cow::Borrowed(tok));
        i += 1;
    }
    (args, params)
}

/// Whitespace-split tokens as borrowed slices; quoted spans keep whitespace
/// and their surrounding quotes intact. No per-token allocation.
pub fn tokenize(s: &str) -> Vec<&str> {
    // Fast path: ASCII-only, quote-free lines need no quote tracking —
    // `split_ascii_whitespace` is exact there (Unicode whitespace and quotes
    // are both non-ASCII-or-quote, so the checks are exhaustive).
    if s.is_ascii() && !s.contains('\'') && !s.contains('"') {
        return s.split_ascii_whitespace().collect();
    }
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut in_single = false;
    let mut in_double = false;
    for (i, ch) in s.char_indices() {
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double && ch.is_whitespace() {
            if let Some(st) = start.take() {
                out.push(&s[st..i]);
            }
            continue;
        }
        if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

pub fn element_node_count(etype: char) -> Option<usize> {
    match etype {
        'M' => Some(4),
        'Q' => Some(3),
        'D' => Some(2),
        'J' => Some(3),
        'Z' => Some(3),
        'L' => Some(2),
        'V' => Some(2),
        'I' => Some(2),
        'E' => Some(4),
        'F' => Some(2),
        'G' => Some(4),
        'H' => Some(2),
        'B' => Some(2),
        'S' => Some(4),
        'W' => Some(2),
        'T' => Some(4),
        'O' => Some(4),
        'K' => Some(0),
        _ => None,
    }
}

pub fn find_param_start(tokens: &[&str]) -> Option<usize> {
    for i in 0..tokens.len() {
        let tok = tokens[i];
        if tok.contains('=') && tok != "=" {
            return Some(i);
        }
        if tok == "=" {
            return Some(i.saturating_sub(1));
        }
        if i + 1 < tokens.len() && tokens[i + 1] == "=" {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::DialectKind;
    use crate::dialect::get_dialect;

    fn hspice() -> std::sync::Arc<dyn Dialect> {
        get_dialect(DialectKind::Hspice)
    }

    #[test]
    fn finds_subckt_definitions_with_spans() {
        let input = "* title\n.subckt inv a b\n+ w=1u\n.ends\nX1 a b inv\n.subckt buf o i\n.ends\n";
        let defs = subckt_definitions(input, hspice().as_ref());
        assert_eq!(defs, vec![("inv".to_string(), 1), ("buf".to_string(), 5)]);
    }

    #[test]
    fn finds_ref_on_instantiation_and_continuation_lines() {
        let input = ".subckt inv a b\n.ends\nX1 a b inv\n+ w=2u\n";
        let d = hspice();
        assert_eq!(
            subckt_ref_at_line(input, 2, d.as_ref()).as_deref(),
            Some("inv")
        );
        assert_eq!(
            subckt_ref_at_line(input, 3, d.as_ref()).as_deref(),
            Some("inv")
        );
    }

    #[test]
    fn no_ref_on_definition_or_element_lines() {
        let input = ".subckt inv a b\n.ends\nR1 a b 1k\n";
        let d = hspice();
        assert_eq!(subckt_ref_at_line(input, 0, d.as_ref()), None);
        assert_eq!(subckt_ref_at_line(input, 2, d.as_ref()), None);
    }

    #[test]
    fn ref_case_insensitive_match() {
        let input = ".subckt INV a b\n.ends\nx1 a b inv\n";
        let defs = subckt_definitions(input, hspice().as_ref());
        let name = subckt_ref_at_line(input, 2, hspice().as_ref()).unwrap();
        assert!(defs.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)));
    }

    #[test]
    fn spectre_paths_and_arbitrary_instance_labels() {
        let dialect = get_dialect(DialectKind::Spectre);
        let text = r#"include "core models.scs" section=tt
// include "comment.scs"
vec_include "test.vec"
ahdl_include "cell.va"
include "part.scs" // trailing
stage (in out) Driver
"#;
        let paths = include_paths(text, dialect.as_ref());
        assert_eq!(paths, ["core models.scs", "part.scs"]);
        assert_eq!(
            scan_subckt_defs_and_includes(text, dialect.as_ref()).1,
            paths
        );
        assert_eq!(
            subckt_ref_at_line(text, 5, dialect.as_ref()).as_deref(),
            Some("Driver")
        );
        assert_eq!(include_paths(text, hspice().as_ref()), Vec::<String>::new());
        assert_eq!(
            include_paths(".lib TT\n.lib 'deck' TT\n", hspice().as_ref()),
            ["deck"]
        );
    }

    #[test]
    fn extracts_include_paths() {
        let input = "\
.INCLUDE \"/abs/path/a.spice\"\n\
.inc rel/b.spice\n\
.lib 'libfile.l' section\n\
X1 a b inv\n\
.model n nmos\n\
.include \"/path with spaces/c.spice\"\n";
        let paths = include_paths(input, hspice().as_ref());
        assert_eq!(
            paths,
            vec![
                "/abs/path/a.spice".to_string(),
                "rel/b.spice".to_string(),
                "libfile.l".to_string(),
                "/path with spaces/c.spice".to_string(),
            ]
        );
    }

    #[test]
    fn ignores_directive_lookalikes() {
        let input = ".include2 x\n.incident y\n";
        assert!(include_paths(input, hspice().as_ref()).is_empty());
    }

    #[test]
    fn comment_severs_continuation_attachment() {
        let input = "Rload out gnd 10k\n* Xinv in out inv\n+ w=2u\n";
        let spans = logical_line_spans(input, hspice().as_ref());
        // Rload unchanged; the + line is orphaned, NOT merged into Rload
        assert_eq!(spans[0].2, "Rload out gnd 10k");
        assert_eq!(spans[2].2, "+ w=2u");
    }

    #[test]
    fn blank_lines_do_not_sever_continuation() {
        let input = "R1 a b 1k\n\n+ tc=1\n";
        let spans = logical_line_spans(input, hspice().as_ref());
        assert_eq!(spans[0].2, "R1 a b 1k tc=1");
    }

    #[test]
    fn adjacent_continuation_still_attaches() {
        let input = "M1 a b c d nch w=1u\n+ ad=0.5p\n";
        let spans = logical_line_spans(input, hspice().as_ref());
        assert_eq!(spans.len(), 1);
        assert!(spans[0].2.contains("ad=0.5p"));
    }

    #[test]
    fn keeps_full_positional_tokens_for_a_five_terminal_mos() {
        let input = "M1 d g s b t nch w=1u\n";
        let file = parse_str(input, hspice());
        let Stmt::Instance(inst) = &file.stmts[0] else {
            panic!("expected an instance");
        };
        assert_eq!(
            inst.positional
                .iter()
                .map(|token| token.as_ref())
                .collect::<Vec<_>>(),
            ["d", "g", "s", "b", "t", "nch"]
        );
        assert_eq!(
            inst.nodes
                .iter()
                .map(|token| token.as_ref())
                .collect::<Vec<_>>(),
            ["d", "g", "s", "b"]
        );
        assert_eq!(inst.model_or_value.as_deref(), Some("t"));
    }

    #[test]
    fn joins_spectre_subckt_with_backslash_continuation() {
        let d = get_dialect(DialectKind::Spectre);
        let input = "subckt INV A Y \\\n  VDD VSS\nends INV\n";
        let file = parse_str(input, d);
        assert_eq!(file.stmts.len(), 1);
        let Stmt::Subckt(sub) = &file.stmts[0] else {
            panic!("expected a subckt, got {:?}", file.stmts);
        };
        assert_eq!(sub.name, "INV");
        assert_eq!(
            sub.ports.iter().map(|p| p.as_ref()).collect::<Vec<_>>(),
            ["A", "Y", "VDD", "VSS"]
        );
        assert_eq!(sub.body.len(), 0);
    }

    #[test]
    fn strips_inline_comment_before_joining_continuation() {
        let d = get_dialect(DialectKind::Spectre);
        let input = "subckt INV A Y // comment\n+ VDD VSS\nends INV\n";
        let spans = logical_line_spans(input, d.as_ref());
        assert_eq!(spans.len(), 2);
        let file = parse_str(input, d);
        let Stmt::Subckt(sub) = &file.stmts[0] else {
            panic!("expected a subckt, got {:?}", file.stmts);
        };
        assert_eq!(sub.name, "INV");
        assert_eq!(
            sub.ports.iter().map(|p| p.as_ref()).collect::<Vec<_>>(),
            ["A", "Y", "VDD", "VSS"]
        );
    }

    #[test]
    fn parses_spectre_paren_ports_header_params_inline_and_mixed_sections() {
        let d = get_dialect(DialectKind::Spectre);
        let input = "inline subckt INV (A Y VDD VSS) w=1u\nends INV\n";
        let file = parse_str(input, d.clone());
        let Stmt::Subckt(sub) = &file.stmts[0] else {
            panic!("expected a subckt, got {:?}", file.stmts);
        };
        assert_eq!(sub.name, "INV");
        assert_eq!(
            sub.ports.iter().map(|p| p.as_ref()).collect::<Vec<_>>(),
            ["A", "Y", "VDD", "VSS"]
        );
        assert_eq!(
            sub.params
                .iter()
                .map(|p| (p.key.as_ref(), p.value.as_ref()))
                .collect::<Vec<_>>(),
            [("w", "1u")]
        );

        let mixed = "simulator lang=spice\n\
.subckt INV A Y\n\
+ VDD VSS\n\
.ends INV\n\
simulator lang=spectre\n\
subckt BUF A Y VDD VSS\n\
ends BUF\n";
        let file = parse_str(mixed, hspice());
        let names: Vec<_> = file
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Subckt(sub) => Some(sub.name.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["INV", "BUF"]);
    }

    /// Joining must stay linear: a port list can span thousands of lines.
    /// Every string of up to `length` symbols.
    fn strings(symbols: &[&str], length: u32) -> impl Iterator<Item = String> {
        let base = symbols.len();
        (0..base.pow(length)).map(move |mut code| {
            let mut text = String::new();
            for _ in 0..length {
                text.push_str(symbols[code % base]);
                code /= base;
            }
            text
        })
    }

    #[test]
    fn inline_comment_matches_a_plain_scan() {
        fn plain(line: &str, delim: Option<u8>) -> Option<usize> {
            let bytes = line.as_bytes();
            let mut quote = None;
            for (i, &b) in bytes.iter().enumerate() {
                if quote.is_some() {
                    if quote == Some(b) {
                        quote = None;
                    }
                    continue;
                }
                let before = i == 0 || b" \t=,".contains(&bytes[i - 1]);
                let after = bytes.get(i + 1).is_none_or(|next| b" \t".contains(next));
                if b == b'\'' || b == b'"' {
                    quote = Some(b);
                } else if (before && bytes[i..].starts_with(b"//"))
                    || (Some(b) == delim && (before || after))
                {
                    return Some(i);
                }
            }
            None
        }
        let pad = "$X=762.690 $Y=687.397 ".repeat(4);
        for (dialect, delim) in [
            (DialectKind::Hspice, Some(b'$')),
            (DialectKind::Ngspice, Some(b';')),
            (DialectKind::Spectre, None),
        ] {
            let grammar = get_dialect(dialect);
            let own = if delim == Some(b';') { ";" } else { "$" };
            for text in strings(&["", "a", " ", own, "/", "'", "\"", "="], 5) {
                // The second pair puts the text across a block boundary.
                let far = format!("{}{text}", "x".repeat(BLOCK - 4));
                for line in [format!("{text}{pad}"), format!("{far}{pad}"), text, far] {
                    assert_eq!(
                        inline_comment_start(&line, grammar.as_ref()),
                        plain(&line, delim),
                        "{dialect:?} {line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn first_line_ending_matches_a_plain_search() {
        let symbols = [
            "a", "\t", "\n", "\r", "\x0b", "\x1e", "\u{85}", "\u{a0}", "\u{2028}", "\u{2026}",
        ];
        for text in strings(&symbols, 4) {
            for pad in [0, 30, 254, 300] {
                let text = format!("{}{text}", "x".repeat(pad));
                let plain = text.match_indices(LINE_ENDINGS).next().map(|(at, found)| {
                    let pair = text[at..].starts_with("\r\n");
                    (at, at + if pair { 2 } else { found.len() })
                });
                assert_eq!(first_line_ending(text.as_bytes()), plain, "{text:?}");
            }
        }
    }

    #[test]
    fn long_continuations_join_in_linear_time() {
        let dialect = crate::dialect::get_dialect(crate::dialect::DialectKind::Ngspice);
        let port = "p".repeat(60);
        let time = |count: usize| {
            let text = format!(
                ".subckt big\n{}",
                format!("+ {port} ; note\n").repeat(count)
            );
            (0..3)
                .map(|_| {
                    let start = std::time::Instant::now();
                    let spans = logical_line_spans(&text, dialect.as_ref());
                    let elapsed = start.elapsed();
                    assert_eq!(spans.len(), 1);
                    assert_eq!((spans[0].0, spans[0].1), (0, count));
                    assert_eq!(
                        spans[0].2.len(),
                        ".subckt big".len() + count * (port.len() + 1) + " ; note".len()
                    );
                    elapsed
                })
                .min()
                .unwrap()
        };
        // Eight times the lines cost about 8x when linear, 64x when quadratic.
        let (short, long) = (time(4_000), time(32_000));
        assert!(long < short * 16, "{short:?} -> {long:?}");
    }
}
