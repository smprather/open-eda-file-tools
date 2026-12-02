//! SPEF / DSPF parasitic-exchange parser.
//!
//! The parallel reader parses the header and `*NAME_MAP` first, then
//! processes independent `*D_NET` and `*R_NET` blocks with Rayon. Summary
//! queries can also use [`SummaryMode::Stream`] to buffer one block at a time.
//!
//! DSPF shares the section layout and uses SPICE-style connection attributes
//! such as `*C x y` and `*D cell`. Inline `$` comments can carry layer or
//! coordinate metadata and are retained as extensions.

use rayon::prelude::*;
use std::io::{self, BufRead, Read};
use std::path::Path;

use crate::Error;

/// SPEF or DSPF header metadata and resolved port names.
#[derive(Clone, Debug, PartialEq)]
pub struct PexHeader {
    pub standard: String,
    pub design: String,
    pub date: String,
    pub vendor: String,
    pub program: String,
    pub version: String,
    pub design_flow: String,
    pub divider: String,
    pub delimiter: String,
    pub bus_delimiter: String,
    pub t_unit: String,
    pub c_unit: String,
    pub r_unit: String,
    pub l_unit: String,
    pub ports: Vec<(String, String)>,
}

impl Default for PexHeader {
    fn default() -> Self {
        Self {
            standard: String::new(),
            design: String::new(),
            date: String::new(),
            vendor: String::new(),
            program: String::new(),
            version: String::new(),
            design_flow: String::new(),
            divider: "/".to_string(),
            delimiter: ":".to_string(),
            bus_delimiter: "[]".to_string(),
            t_unit: String::new(),
            c_unit: String::new(),
            r_unit: String::new(),
            l_unit: String::new(),
            ports: Vec::new(),
        }
    }
}

/// A net terminal and its connection attributes.
#[derive(Clone, Debug, PartialEq)]
pub struct PexConn {
    pub name: String,
    pub direction: String,
    pub attrs: Vec<String>,
    pub x: Option<f64>,
    pub y: Option<f64>,
}

/// A ground or coupling capacitor. Ground capacitors have no second node.
#[derive(Clone, Debug, PartialEq)]
pub struct PexCap {
    pub id: String,
    pub node1: String,
    pub node2: Option<String>,
    pub value: f64,
    pub ext: Option<String>,
}

/// A resistor between two nodes.
#[derive(Clone, Debug, PartialEq)]
pub struct PexRes {
    pub id: String,
    pub node1: String,
    pub node2: String,
    pub value: f64,
    pub ext: Option<String>,
}

/// An electrical net and its optional connection, capacitor, and resistor entries.
#[derive(Clone, Debug, PartialEq)]
pub struct PexNet {
    pub name: String,
    /// Total capacitance declared in the net header.
    pub total_cap: f64,
    pub ground_cap: f64,
    pub coupling_cap: f64,
    pub conns: Vec<PexConn>,
    pub caps: Vec<PexCap>,
    pub res: Vec<PexRes>,
    pub ext: Option<String>,
}

/// Per-net capacitance and resistance totals in the units from the file header.
#[derive(Clone, Debug, PartialEq)]
pub struct PexSummary {
    pub name: String,
    /// Total capacitance declared in the net header.
    pub total_cap: f64,
    pub ground_cap: f64,
    pub coupling_cap: f64,
    pub cap_count: usize,
    pub res_count: usize,
    /// Sum of the resistor values in this net.
    pub res_total: f64,
}

/// Header and electrical nets in file order.
#[derive(Clone, Debug, PartialEq)]
pub struct PexFile {
    pub header: PexHeader,
    pub nets: Vec<PexNet>,
}

/// Histogram of the total capacitance declared for each electrical net.
#[derive(Clone, Debug, PartialEq)]
pub struct PexHistogram {
    pub min: f64,
    pub max: f64,
    /// Bin edges, including the upper edge of the last bin.
    pub bounds: Vec<f64>,
    pub counts: Vec<u64>,
}

struct Line<'a> {
    start: usize,
    end: usize,
    bytes: &'a [u8],
}

struct Lines<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Lines<'a> {
    type Item = Line<'a>;
    fn next(&mut self) -> Option<Line<'a>> {
        if self.pos >= self.data.len() {
            return None;
        }
        let start = self.pos;
        let end = self.data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(self.data.len(), |offset| start + offset);
        self.pos = if end < self.data.len() { end + 1 } else { end };
        let mut bytes = &self.data[start..end];
        if bytes.last() == Some(&b'\r') {
            bytes = &bytes[..bytes.len() - 1];
        }
        Some(Line { start, end, bytes })
    }
}

fn trim(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

fn split_extension(line: &[u8]) -> (&[u8], Option<&[u8]>) {
    if let Some(index) = line.iter().position(|&byte| byte == b'$') {
        let ext = trim(&line[index + 1..]);
        (trim(&line[..index]), (!ext.is_empty()).then_some(ext))
    } else {
        (trim(line), None)
    }
}

fn extension_text(ext: Option<&[u8]>) -> Option<String> {
    ext.map(|bytes| String::from_utf8_lossy(bytes).into_owned())
}

fn is_comment(line: &[u8]) -> bool {
    line.starts_with(b"//") || line.starts_with(b"/*")
}

fn resolve_name(token: &str, names: &[Option<String>], delimiter: char) -> String {
    if let Some(rest) = token.strip_prefix('*') {
        let digits = rest
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits > 0 {
            if let Ok(id) = rest[..digits].parse::<usize>() {
                if let Some(Some(name)) = names.get(id) {
                    return format!("{name}{}", &rest[digits..]);
                }
            }
        }
    } else if let Some(index) = token.find(delimiter) {
        let (head, tail) = token.split_at(index);
        if let Some(rest) = head.strip_prefix('*') {
            if let Ok(id) = rest.parse::<usize>() {
                if let Some(Some(name)) = names.get(id) {
                    return format!("{name}{tail}");
                }
            }
        }
    }
    token.to_string()
}

fn path_io_error(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    crate::input::open(path)
        .and_then(|mut reader| reader.read_to_end(&mut data))
        .map_err(|err| path_io_error(path, err))?;
    Ok(data)
}

fn net_start(line: &[u8]) -> bool {
    matches!(
        header_keyword(line),
        Some("D_NET" | "R_NET" | "D_PNET" | "R_PNET")
    )
}

fn is_physical(line: &[u8]) -> bool {
    matches!(header_keyword(line), Some("D_PNET" | "R_PNET"))
}

fn header_keyword(line: &[u8]) -> Option<&str> {
    let rest = line.strip_prefix(b"*")?;
    let end = rest
        .iter()
        .position(|byte| byte.is_ascii_whitespace() || *byte == b'$')
        .unwrap_or(rest.len());
    std::str::from_utf8(&rest[..end]).ok()
}

fn header_value(line: &[u8], keyword: &str) -> Option<String> {
    let text = std::str::from_utf8(line).ok()?;
    let rest = text.strip_prefix('*')?.strip_prefix(keyword)?;
    if rest.is_empty() {
        return Some(String::new());
    }
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    Some(unquote(rest.trim()))
}

fn name_map_entry(content: &[u8]) -> Option<(usize, String)> {
    let rest = content.strip_prefix(b"*")?;
    let digits = rest
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(rest.len());
    let id = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
    let name = std::str::from_utf8(trim(&rest[digits..])).ok()?;
    Some((id, name.to_owned()))
}

fn port_entry(content: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(content).ok()?;
    let mut fields = text.split_ascii_whitespace();
    let name = fields.next()?;
    let tagged = name == "*P";
    let name = if tagged {
        fields.next()?
    } else if name
        .strip_prefix('*')
        .is_some_and(|rest| !rest.as_bytes().first().is_some_and(u8::is_ascii_digit))
    {
        return None;
    } else {
        name
    };
    let direction = fields.next()?;
    (tagged || matches!(direction, "I" | "O" | "B"))
        .then(|| (name.to_owned(), direction.to_owned()))
}

#[derive(Default)]
struct HeaderBuilder {
    header: PexHeader,
    section: &'static str,
    name_map_entries: Vec<(usize, String)>,
    ports: Vec<(String, String)>,
}

impl HeaderBuilder {
    fn push(&mut self, content: &[u8]) {
        if content.is_empty() || is_comment(content) {
            return;
        }
        if self.section == "name_map"
            && let Some(entry) = name_map_entry(content)
        {
            self.name_map_entries.push(entry);
            return;
        }
        if self.section == "ports"
            && let Some(entry) = port_entry(content)
        {
            self.ports.push(entry);
            return;
        }
        if let Some(keyword) = header_keyword(content) {
            self.section = "";
            let header = &mut self.header;
            match keyword {
                "SPEF" | "DSPF" => {
                    header.standard = header_value(content, keyword).unwrap_or_default();
                }
                "DESIGN" => header.design = header_value(content, "DESIGN").unwrap_or_default(),
                "DATE" => header.date = header_value(content, "DATE").unwrap_or_default(),
                "VENDOR" => header.vendor = header_value(content, "VENDOR").unwrap_or_default(),
                "PROGRAM" => header.program = header_value(content, "PROGRAM").unwrap_or_default(),
                "VERSION" => header.version = header_value(content, "VERSION").unwrap_or_default(),
                "DESIGN_FLOW" => {
                    header.design_flow = header_value(content, "DESIGN_FLOW").unwrap_or_default();
                }
                "DIVIDER" => header.divider = header_value(content, "DIVIDER").unwrap_or_default(),
                "DELIMITER" => {
                    header.delimiter = header_value(content, "DELIMITER").unwrap_or_default();
                }
                "BUS_DELIMITER" => {
                    header.bus_delimiter =
                        header_value(content, "BUS_DELIMITER").unwrap_or_default();
                }
                "T_UNIT" => header.t_unit = header_value(content, "T_UNIT").unwrap_or_default(),
                "C_UNIT" => header.c_unit = header_value(content, "C_UNIT").unwrap_or_default(),
                "R_UNIT" => header.r_unit = header_value(content, "R_UNIT").unwrap_or_default(),
                "L_UNIT" => header.l_unit = header_value(content, "L_UNIT").unwrap_or_default(),
                "NAME_MAP" => self.section = "name_map",
                "PORTS" => self.section = "ports",
                _ => {}
            }
        }
    }

    fn finish(self) -> (PexHeader, Vec<Option<String>>) {
        let Self {
            mut header,
            name_map_entries,
            ports,
            ..
        } = self;
        let max_id = name_map_entries
            .iter()
            .map(|(id, _)| *id)
            .max()
            .unwrap_or(0);
        let mut names = vec![None; max_id + 1];
        for (id, name) in name_map_entries {
            names[id] = Some(name);
        }
        let delimiter = header.delimiter.chars().next().unwrap_or(':');
        header.ports = ports
            .into_iter()
            .map(|(name, direction)| (resolve_name(&name, &names, delimiter), direction))
            .collect();
        (header, names)
    }
}

fn parse_header(data: &[u8]) -> (PexHeader, Vec<Option<String>>, usize) {
    let mut builder = HeaderBuilder::default();
    let mut first_net = data.len();
    for line in (Lines { data, pos: 0 }) {
        let (content, _) = split_extension(line.bytes);
        if net_start(content) {
            first_net = line.start;
            break;
        }
        builder.push(content);
    }
    let (header, names) = builder.finish();
    (header, names, first_net)
}

const UNTERMINATED_NET: &str = "unterminated net block (missing *END)";

fn index_blocks(data: &[u8], start: usize) -> Result<Vec<(usize, usize)>, String> {
    let mut blocks = Vec::new();
    let mut current: Option<(usize, bool)> = None;
    for line in (Lines { data, pos: start }) {
        let content = trim(line.bytes);
        if content.is_empty() || is_comment(content) {
            continue;
        }
        if net_start(content) {
            if current.is_some() {
                return Err(UNTERMINATED_NET.to_owned());
            }
            current = Some((line.start, is_physical(content)));
            continue;
        }
        if let Some((block_start, physical)) = current {
            if header_keyword(content) == Some("END") {
                if !physical {
                    blocks.push((block_start, line.end));
                }
                current = None;
            }
        }
    }
    if current.is_some() {
        return Err(UNTERMINATED_NET.to_owned());
    }
    Ok(blocks)
}

fn rc_value(
    net: &str,
    section: &str,
    id: Option<&str>,
    token: Option<&str>,
) -> Result<f64, String> {
    let parse = |value: &str| value.parse::<f64>().ok().filter(|value| value.is_finite());
    let value = token.and_then(|token| {
        if let Some((min, rest)) = token.split_once(':') {
            let (typ, max) = rest.split_once(':')?;
            parse(min)?;
            parse(max)?;
            parse(typ)
        } else {
            parse(token)
        }
    });
    value.ok_or_else(|| {
        let record = id.map_or_else(
            || section.to_owned(),
            |id| format!("{section} record {id:?}"),
        );
        match token {
            Some(token) => format!("net {net:?}, {record}: invalid RC value {token:?}"),
            None => format!("net {net:?}, {record}: missing RC value"),
        }
    })
}

struct ParsedNet {
    summary: PexSummary,
    conns: Vec<PexConn>,
    caps: Vec<PexCap>,
    res: Vec<PexRes>,
    ext: Option<String>,
}

impl ParsedNet {
    fn into_net(self) -> PexNet {
        PexNet {
            name: self.summary.name,
            total_cap: self.summary.total_cap,
            ground_cap: self.summary.ground_cap,
            coupling_cap: self.summary.coupling_cap,
            conns: self.conns,
            caps: self.caps,
            res: self.res,
            ext: self.ext,
        }
    }
}

fn parse_net_block(
    block: &[u8],
    names: &[Option<String>],
    delimiter: char,
    keep_entries: bool,
) -> Result<ParsedNet, String> {
    let mut lines = Lines {
        data: block,
        pos: 0,
    };
    let Some(first) = lines.next() else {
        return Err("empty net block".to_string());
    };
    let (first_content, first_ext) = split_extension(first.bytes);
    let first_text = std::str::from_utf8(first_content).unwrap_or("");
    let mut fields = first_text.split_ascii_whitespace();
    let kind = fields.next().unwrap_or("");
    if kind != "*D_NET" && kind != "*R_NET" {
        return Err(format!("unsupported net header {kind}"));
    }
    let raw_name = fields.next().unwrap_or("");
    let name = resolve_name(raw_name, names, delimiter);
    let total_cap = rc_value(&name, kind, None, fields.next())?;

    let mut mode = "";
    let mut conns = Vec::new();
    let mut caps = Vec::new();
    let mut res = Vec::new();
    let mut ground_cap = 0.0;
    let mut coupling_cap = 0.0;
    let mut cap_count = 0usize;
    let mut res_count = 0usize;
    let mut res_total = 0.0;

    for line in lines {
        let (content, ext) = split_extension(line.bytes);
        if content.is_empty() || is_comment(content) {
            continue;
        }
        let text = std::str::from_utf8(content).unwrap_or("");
        if content.starts_with(b"*") {
            match text.split_ascii_whitespace().next().unwrap_or("") {
                "*CONN" => {
                    mode = "conn";
                    continue;
                }
                "*CAP" => {
                    mode = "cap";
                    continue;
                }
                "*RES" => {
                    mode = "res";
                    continue;
                }
                "*INDUC" => {
                    mode = "induc";
                    continue;
                }
                "*END" => break,
                _ => {}
            }
        }
        match mode {
            "conn" if keep_entries => {
                let mut fields = text.split_ascii_whitespace();
                let tag = fields.next().unwrap_or("");
                if tag != "*P" && tag != "*I" {
                    continue;
                }
                let raw = fields.next().unwrap_or("");
                let direction = fields.next().unwrap_or("").to_string();
                let attrs: Vec<String> = fields.map(str::to_string).collect();
                let mut x = None;
                let mut y = None;
                let mut index = 0;
                while index < attrs.len() {
                    if attrs[index] == "*C" && index + 2 < attrs.len() {
                        x = attrs[index + 1].parse().ok();
                        y = attrs[index + 2].parse().ok();
                        index += 3;
                    } else {
                        index += 1;
                    }
                }
                conns.push(PexConn {
                    name: resolve_name(raw, names, delimiter),
                    direction,
                    attrs,
                    x,
                    y,
                });
            }
            "cap" => {
                let mut fields = text.split_ascii_whitespace();
                let id = fields.next();
                let node1 = fields.next();
                let third = fields.next();
                let (node2, value) = match fields.next() {
                    Some(fourth) => (third, Some(fourth)),
                    None => (None, third),
                };
                let value = rc_value(&name, "*CAP", id, value)?;
                if let Some(extra) = fields.next() {
                    return Err(format!(
                        "net {name:?}, *CAP record {:?}: unexpected token {extra:?}",
                        id.unwrap_or_default()
                    ));
                }
                if node2.is_some() {
                    coupling_cap += value;
                } else {
                    ground_cap += value;
                }
                cap_count += 1;
                if keep_entries {
                    caps.push(PexCap {
                        id: id.unwrap_or_default().to_owned(),
                        node1: resolve_name(node1.unwrap_or_default(), names, delimiter),
                        node2: node2.map(|node| resolve_name(node, names, delimiter)),
                        value,
                        ext: extension_text(ext),
                    });
                }
            }
            "res" => {
                let mut fields = text.split_ascii_whitespace();
                let id = fields.next();
                let node1 = fields.next();
                let node2 = fields.next();
                let value = rc_value(&name, "*RES", id, fields.next())?;
                res_total += value;
                res_count += 1;
                if keep_entries {
                    res.push(PexRes {
                        id: id.unwrap_or_default().to_owned(),
                        node1: resolve_name(node1.unwrap_or_default(), names, delimiter),
                        node2: resolve_name(node2.unwrap_or_default(), names, delimiter),
                        value,
                        ext: extension_text(ext),
                    });
                }
            }
            _ => {}
        }
    }

    let summary = PexSummary {
        name,
        total_cap,
        ground_cap,
        coupling_cap,
        cap_count,
        res_count,
        res_total,
    };
    Ok(ParsedNet {
        summary,
        conns,
        caps,
        res,
        ext: extension_text(first_ext),
    })
}

struct NetStream<'a> {
    path: &'a Path,
    reader: Box<dyn BufRead + Send>,
    line: Vec<u8>,
}

impl NetStream<'_> {
    fn read_line(&mut self) -> io::Result<bool> {
        self.line.clear();
        self.reader
            .read_until(b'\n', &mut self.line)
            .map(|count| count != 0)
            .map_err(|err| path_io_error(self.path, err))
    }

    fn read_nets<T>(
        mut self,
        mut parse: impl FnMut(&[u8]) -> Result<T, String>,
    ) -> Result<Vec<T>, Error> {
        let mut results = Vec::new();
        let mut block = Vec::new();
        let mut electrical = None;
        // `open_stream` leaves the first net header in `line`.
        while !self.line.is_empty() {
            let content = trim(&self.line);
            if net_start(content) {
                if electrical.is_some() {
                    break;
                }
                electrical = Some(!is_physical(content));
            }
            if electrical == Some(true) {
                block.extend_from_slice(&self.line);
            }
            if header_keyword(content) == Some("END") {
                if electrical.take() == Some(true) {
                    results.push(parse(&block)?);
                    block.clear();
                }
            }
            if !self.read_line()? {
                break;
            }
        }
        if electrical.is_some() {
            return Err(format!("{}: {UNTERMINATED_NET}", self.path.display()).into());
        }
        Ok(results)
    }
}

fn open_stream(path: &Path) -> Result<(PexHeader, Vec<Option<String>>, NetStream<'_>), Error> {
    let reader = crate::input::open(path).map_err(|err| path_io_error(path, err))?;
    let mut stream = NetStream {
        path,
        reader,
        line: Vec::new(),
    };
    let mut builder = HeaderBuilder::default();
    while stream.read_line()? {
        let (content, _) = split_extension(&stream.line);
        if net_start(content) {
            break;
        }
        builder.push(content);
    }
    let (header, names) = builder.finish();
    Ok((header, names, stream))
}

fn parse_nets<T: Send>(
    path: &Path,
    keep_entries: bool,
    mode: SummaryMode,
    convert: impl Fn(ParsedNet) -> T + Sync,
) -> Result<(PexHeader, Vec<T>), Error> {
    match mode {
        SummaryMode::Parallel => {
            let data = read_bytes(path)?;
            let (header, names, first_net) = parse_header(&data);
            let delimiter = header.delimiter.chars().next().unwrap_or(':');
            let blocks = index_blocks(&data, first_net)?;
            let results = crate::threads::install(|| {
                blocks
                    .par_iter()
                    .map(|(start, end)| {
                        parse_net_block(&data[*start..*end], &names, delimiter, keep_entries)
                            .map(&convert)
                    })
                    .collect::<Result<Vec<_>, _>>()
            })?;
            Ok((header, results))
        }
        SummaryMode::Stream => {
            let (header, names, stream) = open_stream(path)?;
            let delimiter = header.delimiter.chars().next().unwrap_or(':');
            let results = stream.read_nets(|block| {
                parse_net_block(block, &names, delimiter, keep_entries).map(&convert)
            })?;
            Ok((header, results))
        }
    }
}

/// Select how per-net summaries are read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SummaryMode {
    /// Read the whole file and parse net blocks in parallel.
    #[default]
    Parallel,
    /// Buffer one net block at a time to limit memory use.
    Stream,
}

/// Read the header and resolve port names, stopping at the first net header.
///
/// Detects plain or gzip-compressed input by its contents.
pub fn header(path: &Path) -> Result<PexHeader, Error> {
    let (header, _, _) = open_stream(path)?;
    Ok(header)
}

/// Read the header and electrical nets from a plain or gzip-compressed file.
///
/// Set `keep_entries` to `false` to leave the connection, capacitor, and
/// resistor lists empty while retaining each net's capacitance totals.
/// Use [`summaries`] to include per-net resistor counts and totals.
pub fn parse(path: &Path, keep_entries: bool) -> Result<PexFile, Error> {
    let (header, nets) = parse_nets(
        path,
        keep_entries,
        SummaryMode::Parallel,
        ParsedNet::into_net,
    )?;
    Ok(PexFile { header, nets })
}

/// Read a file with entries omitted, buffering at most one net block at a time.
pub fn parse_streaming(path: &Path) -> Result<PexFile, Error> {
    let (header, nets) = parse_nets(path, false, SummaryMode::Stream, ParsedNet::into_net)?;
    Ok(PexFile { header, nets })
}

/// Read per-net electrical RC totals in file order without retaining entries.
///
/// Detects plain or gzip-compressed input by its contents.
pub fn summaries(path: &Path, mode: SummaryMode) -> Result<Vec<PexSummary>, Error> {
    summaries_with_header(path, mode).map(|(_, summaries)| summaries)
}

/// Read the header and per-net electrical RC totals from a single open.
pub fn summaries_with_header(
    path: &Path,
    mode: SummaryMode,
) -> Result<(PexHeader, Vec<PexSummary>), Error> {
    parse_nets(path, false, mode, |net| net.summary)
}

/// Bin each electrical net by its declared total capacitance.
///
/// Returns empty bounds and counts if there are no electrical nets or if
/// `bins` is zero.
pub fn histogram(path: &Path, bins: usize, mode: SummaryMode) -> Result<PexHistogram, Error> {
    let summaries = summaries(path, mode)?;
    if summaries.is_empty() || bins == 0 {
        return Ok(PexHistogram {
            min: 0.0,
            max: 0.0,
            bounds: Vec::new(),
            counts: Vec::new(),
        });
    }
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for summary in &summaries {
        min = min.min(summary.total_cap);
        max = max.max(summary.total_cap);
    }
    if !(max > min) {
        max = min + 1.0;
    }
    let width = (max - min) / bins as f64;
    let mut counts = vec![0u64; bins];
    let mut bounds = Vec::with_capacity(bins + 1);
    for index in 0..=bins {
        bounds.push(min + width * index as f64);
    }
    for summary in &summaries {
        let mut index = ((summary.total_cap - min) / width) as isize;
        if index < 0 {
            index = 0;
        }
        if index as usize >= bins {
            index = bins as isize - 1;
        }
        counts[index as usize] += 1;
    }
    Ok(PexHistogram {
        min,
        max,
        bounds,
        counts,
    })
}
