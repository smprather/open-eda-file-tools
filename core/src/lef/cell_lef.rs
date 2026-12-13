//! Public cell-LEF API.
//!
//! Parses `MACRO` bodies from cell LEF libraries into an immutable model kept
//! entirely in LEF microns. The DEF database-unit conversion used by
//! `instance_bboxes` is applied downstream of this model so a cell library
//! never changes meaning based on a design's `UNITS DISTANCE MICRONS` value.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;

use super::layer::{CutClassData, LayerData, LayerDirection, LayerKind, LayerStack};
use super::lexer::{Lexer, Token, open_input};
use super::routing_rules::{parse_minimum_cut, parse_spacing_table};
use super::via::{ViaDef, ViaRule, parse_generated_rule, parse_geometry, parse_via};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum LefError {
    Io(io::Error),
    Value(String),
}

impl fmt::Display for LefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LefError::Io(err) => write!(f, "{err}"),
            LefError::Value(msg) => write!(f, "{msg}"),
        }
    }
}

pub(super) fn value_error<T>(msg: String) -> LefResult<T> {
    Err(LefError::Value(msg))
}

/// Keep the `io::ErrorKind` so the Python bindings still map to the right
/// `OSError` subclass while the message carries the offending path.
fn io_error(path: &Path, err: io::Error) -> LefError {
    LefError::Io(io::Error::new(
        err.kind(),
        format!("{}: {err}", path.display()),
    ))
}

impl From<LefError> for crate::Error {
    fn from(err: LefError) -> Self {
        match err {
            LefError::Io(err) => crate::Error::Io(err),
            LefError::Value(message) => crate::Error::Message(message),
        }
    }
}

pub(super) type LefResult<T> = Result<T, LefError>;

/// `"cells.lef: MACRO BUF "` or `"cells.lef: MACRO BUF PIN A: "`.
fn context(path: &Path, macro_name: &str, pin_name: Option<&str>) -> String {
    match pin_name {
        Some(pin) => format!("{}: MACRO {macro_name} PIN {pin}: ", path.display()),
        None => format!("{}: MACRO {macro_name} ", path.display()),
    }
}

// ---------------------------------------------------------------------------
// Micron-domain model
// ---------------------------------------------------------------------------

/// A pin-port rectangle in LEF microns.
#[derive(Debug)]
pub struct RectData {
    /// LEF layer name.
    pub layer: String,
    /// Mask number, when present and collected by the options-based parser.
    pub mask: Option<u8>,
    /// Lower x coordinate.
    pub x0: f64,
    /// Lower y coordinate.
    pub y0: f64,
    /// Upper x coordinate.
    pub x1: f64,
    /// Upper y coordinate.
    pub y1: f64,
}

/// A pin-port or obstruction polygon in LEF microns.
#[derive(Debug)]
pub struct PolygonData {
    pub layer: String,
    pub mask: Option<u8>,
    /// Lower x, lower y, upper x, upper y.
    pub bbox: [f64; 4],
    pub points: Vec<(f64, f64)>,
}

/// One LEF `PORT` or `OBS` group.
#[derive(Debug, Default)]
pub struct PortData {
    /// Supported `RECT` geometries in file order.
    pub rects: Vec<Arc<RectData>>,
    /// Supported `POLYGON` geometries in file order.
    pub polygons: Vec<PolygonData>,
    /// Whether the group contained geometry the parser skipped.
    pub unsupported: bool,
}

/// A LEF macro pin and its metadata.
#[derive(Debug)]
pub struct PinData {
    /// Name from the `PIN` declaration.
    pub name: String,
    /// Lowercase `DIRECTION` keyword (for example, `"inout"`), if present.
    pub direction: Option<String>,
    /// Lowercase `USE` keyword (for example, `"power"`), if present.
    pub use_kind: Option<String>,
    /// Port groups in file order.
    pub ports: Vec<Arc<PortData>>,
}

/// A cell macro with dimensions and origin in LEF microns.
#[derive(Debug)]
pub struct MacroData {
    /// Name from the `MACRO` declaration.
    pub name: String,
    /// Width from `SIZE`, or zero when the macro omits `SIZE`.
    pub width: f64,
    /// Height from `SIZE`, or zero when the macro omits `SIZE`.
    pub height: f64,
    /// Whether the macro declared `SIZE`.
    pub has_size: bool,
    /// Origin x coordinate, or zero if omitted.
    pub origin_x: f64,
    /// Origin y coordinate, or zero if omitted.
    pub origin_y: f64,
    /// Uppercase `CLASS` and optional subclass, when collected.
    pub class: Option<String>,
    /// Name from the first `SITE` statement, when collected.
    pub site: Option<String>,
    pins: Vec<Arc<PinData>>,
    pin_index: HashMap<String, usize>,
    obstructions: Vec<PortData>,
}

impl MacroData {
    /// Pins in LEF declaration order.
    pub fn pins(&self) -> &[Arc<PinData>] {
        &self.pins
    }

    /// Look up a pin by its case-sensitive LEF name.
    pub fn pin(&self, name: &str) -> Option<&Arc<PinData>> {
        self.pin_index.get(name).map(|&index| &self.pins[index])
    }

    /// Collected `OBS` groups in LEF declaration order.
    pub fn obstructions(&self) -> &[PortData] {
        &self.obstructions
    }
}

/// A top-level LEF `SITE` declaration and its size in microns.
#[derive(Debug)]
pub struct SiteData {
    /// Name from the `SITE` declaration.
    pub name: String,
    /// Width from `SIZE`.
    pub width: f64,
    /// Height from `SIZE`.
    pub height: f64,
}

/// Cell macros and collected sites, layers, vias and rules from one or more LEF files.
#[derive(Debug, Default)]
pub struct LibraryData {
    macros: Vec<Arc<MacroData>>,
    macro_index: HashMap<String, usize>,
    pub(crate) duplicates: Vec<String>,
    sites: Vec<SiteData>,
    site_index: HashMap<String, usize>,
    layer_stack: LayerStack,
    vias: Vec<ViaDef>,
    via_index: HashMap<String, usize>,
    via_rules: Vec<ViaRule>,
    via_rule_index: HashMap<String, usize>,
}

impl LibraryData {
    /// Macros in first-seen order, with the last definition of each name.
    pub fn macros(&self) -> &[Arc<MacroData>] {
        &self.macros
    }

    /// Look up a macro by its case-sensitive LEF name.
    pub fn macro_by_name(&self, name: &str) -> Option<&Arc<MacroData>> {
        self.macro_index.get(name).map(|&index| &self.macros[index])
    }

    /// Names of macros defined more than once, listed once each in the order
    /// the duplicates were encountered.
    pub fn duplicate_macro_names(&self) -> &[String] {
        &self.duplicates
    }

    /// Sites collected by the metadata reader, in first-seen order with the
    /// last definition of each name.
    pub fn sites(&self) -> &[SiteData] {
        &self.sites
    }

    /// Look up a collected site by its case-sensitive LEF name.
    pub fn site_by_name(&self, name: &str) -> Option<&SiteData> {
        self.site_index.get(name).map(|&index| &self.sites[index])
    }

    /// Technology layers collected by the metadata reader, in first-seen order.
    /// The first definition of each name supplies the layer's properties.
    pub fn layers(&self) -> &[LayerData] {
        &self.layer_stack.layers
    }

    /// Look up a collected layer by its case-sensitive LEF name.
    pub fn layer(&self, name: &str) -> Option<&LayerData> {
        self.layer_stack.get(name)
    }

    /// Vias in first-seen order, with the last definition of each name.
    pub fn vias(&self) -> &[ViaDef] {
        &self.vias
    }

    /// Look up a collected via by its case-sensitive LEF name.
    pub fn via(&self, name: &str) -> Option<&ViaDef> {
        self.via_index.get(name).map(|&index| &self.vias[index])
    }

    /// Generating rules in first-seen order, with the last definition of each name.
    pub fn via_rules(&self) -> &[ViaRule] {
        &self.via_rules
    }

    /// Look up a collected generating rule by its case-sensitive LEF name.
    pub fn via_rule(&self, name: &str) -> Option<&ViaRule> {
        self.via_rule_index
            .get(name)
            .map(|&index| &self.via_rules[index])
    }

    fn insert_site(&mut self, site: SiteData) {
        if let Some(&index) = self.site_index.get(&site.name) {
            self.sites[index] = site;
        } else {
            self.site_index.insert(site.name.clone(), self.sites.len());
            self.sites.push(site);
        }
    }

    /// Last definition wins; the macro keeps its first-seen position so macro
    /// order stays deterministic across files.
    fn insert(&mut self, data: MacroData) {
        match self.macro_index.get(&data.name) {
            Some(&index) => {
                let name = data.name.clone();
                self.macros[index] = Arc::new(data);
                if !self.duplicates.contains(&name) {
                    self.duplicates.push(name);
                }
            }
            None => {
                self.macro_index
                    .insert(data.name.clone(), self.macros.len());
                self.macros.push(Arc::new(data));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Lexer wrapper with single-token pushback
// ---------------------------------------------------------------------------

pub(super) struct LefLexer<R: Read> {
    lexer: Lexer<R>,
    pushed: Option<Token>,
}

impl<R: Read> LefLexer<R> {
    fn new(reader: R) -> Self {
        Self {
            lexer: Lexer::new(reader),
            pushed: None,
        }
    }

    fn next(&mut self) -> LefResult<Option<Token>> {
        if let Some(token) = self.pushed.take() {
            return Ok(Some(token));
        }
        self.lexer.next_token().map_err(LefError::Io)
    }

    fn push(&mut self, token: Token) {
        self.pushed = Some(token);
    }

    pub(super) fn required(&mut self, missing: impl FnOnce() -> String) -> LefResult<Token> {
        match self.next()? {
            Some(token) => Ok(token),
            None => value_error(missing()),
        }
    }

    fn consume_statement(&mut self, missing: impl Fn() -> String) -> LefResult<()> {
        loop {
            match self.next()? {
                Some(token) if token.text == ";" => return Ok(()),
                Some(_) => continue,
                None => return value_error(missing()),
            }
        }
    }

    /// Skip the remainder of a statement after consuming its keyword.
    pub(super) fn skip_statement(&mut self, missing: impl FnOnce() -> String) -> LefResult<()> {
        debug_assert!(self.pushed.is_none());
        match self.lexer.skip_until_semicolon() {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => value_error(missing()),
            Err(err) => Err(LefError::Io(err)),
        }
    }

    pub(super) fn skip_extension(&mut self, missing: impl FnOnce() -> String) -> LefResult<()> {
        while let Some(token) = self.next()? {
            if token.is_keyword("ENDEXT") {
                return Ok(());
            }
        }
        value_error(missing())
    }

    /// LEF closes `MACRO`/`PIN` groups with `END <name>` and `PORT`/`OBS`
    /// groups with a bare `END`. Some writers omit the name, so only consume a
    /// following token when it actually matches.
    fn consume_end_name(&mut self, expected: Option<&str>) -> LefResult<()> {
        let Some(expected) = expected else {
            return Ok(());
        };
        if let Some(token) = self.next()?
            && token.text != expected
        {
            self.push(token);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Pin ports to collect alongside macro and pin metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PinGeometryFilter {
    #[default]
    None,
    /// Ports of pins explicitly marked `USE POWER` or `USE GROUND`.
    PowerGroundOnly,
    /// All ports on macros with class `BLOCK`, `RING` or `PAD`.
    MacroBlockOnly,
    All,
}

/// Macro obstruction geometry to collect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObsFilter {
    #[default]
    None,
    /// Obstructions on macros with class `BLOCK`, `RING` or `PAD`.
    MacroBlockOnly,
    All,
}

/// Selects technology data and macro geometry for the options-based LEF reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LefParseOptions {
    pub parse_layers: bool,
    pub parse_vias: bool,
    pub pin_geometry: PinGeometryFilter,
    pub parse_obs: ObsFilter,
}

impl Default for LefParseOptions {
    fn default() -> Self {
        Self {
            parse_layers: true,
            parse_vias: true,
            pin_geometry: PinGeometryFilter::None,
            parse_obs: ObsFilter::None,
        }
    }
}

#[derive(Clone, Copy)]
enum MacroMode {
    Full,
    Dimensions,
    Metadata { include_pins: bool },
    Targeted(LefParseOptions),
}

/// Parse `paths` in order.
///
/// `selection` limits which `MACRO` bodies are materialized; unselected bodies
/// are skipped without allocating their contents. `collect_pins` is false for
/// the DEF instance-bounding-box path, which needs only `SIZE` and `ORIGIN`.
///
/// An empty `paths` slice yields an empty library here; rejecting it is the
/// public `parse_lef` entry point's job, so the DEF path keeps its old behavior.
pub fn parse_library(
    paths: &[PathBuf],
    selection: Option<&HashSet<String>>,
    collect_pins: bool,
) -> LefResult<LibraryData> {
    let mode = if collect_pins {
        MacroMode::Full
    } else {
        MacroMode::Dimensions
    };
    let mut library = LibraryData::default();
    let files = parse_lef_files(paths, |path| parse_library_file(path, selection, mode));
    for file in files {
        for data in file? {
            library.insert(data);
        }
    }
    Ok(library)
}

/// Read full cell geometry and the technology stack in one pass, with optional
/// macro selection. Used by the Python bindings.
pub fn parse_library_with_technology(
    paths: &[PathBuf],
    selection: Option<&HashSet<String>>,
) -> LefResult<LibraryData> {
    parse_metadata_library(paths, MacroMode::Full, selection, false, true, true)
}

fn parse_lef_files<T: Send>(
    paths: &[PathBuf],
    parse: impl Fn(&Path) -> LefResult<T> + Sync,
) -> Vec<LefResult<T>> {
    match paths {
        [] => Vec::new(),
        [path] => vec![parse(path)],
        _ => crate::threads::install(|| paths.par_iter().map(|path| parse(path)).collect()),
    }
}

fn parse_library_file(
    path: &Path,
    selection: Option<&HashSet<String>>,
    mode: MacroMode,
) -> LefResult<Vec<MacroData>> {
    Ok(parse_metadata_file(path, mode, selection, false, false, false)?.macros)
}

#[derive(Default)]
struct MetadataFile {
    macros: Vec<MacroData>,
    sites: Vec<SiteData>,
    layers: Vec<LayerData>,
    vias: Vec<ViaDef>,
    via_rules: Vec<ViaRule>,
}

fn parse_metadata_file(
    path: &Path,
    mode: MacroMode,
    selection: Option<&HashSet<String>>,
    parse_sites: bool,
    parse_layers: bool,
    parse_vias: bool,
) -> LefResult<MetadataFile> {
    let parse = || {
        let input = open_input(path).map_err(LefError::Io)?;
        let mut lexer = LefLexer::new(input);
        let mut file = MetadataFile::default();
        while let Some(token) = lexer.next()? {
            match token.text.to_ascii_uppercase().as_str() {
                "MACRO" => {
                    let name = group_name(&mut lexer, path, "MACRO")?;
                    if selection.is_none_or(|wanted| wanted.contains(&name)) {
                        file.macros
                            .push(parse_macro_body(&mut lexer, path, &name, mode)?);
                    } else {
                        consume_group(&mut lexer, Some(&name), path, "MACRO", &name)?;
                    }
                }
                "SITE" if parse_sites => {
                    let name = group_name(&mut lexer, path, "SITE")?;
                    file.sites.push(parse_site_body(&mut lexer, path, name)?);
                }
                "LAYER" if parse_layers => {
                    let name = group_name(&mut lexer, path, "LAYER")?;
                    file.layers.push(parse_layer_body(&mut lexer, path, name)?);
                }
                "VIA" if parse_vias => {
                    let name = group_name(&mut lexer, path, "VIA")?;
                    file.vias.push(parse_via(&mut lexer, path, name)?);
                }
                "VIARULE" if parse_vias => {
                    let name = group_name(&mut lexer, path, "VIARULE")?;
                    let first = lexer
                        .required(|| format!("{}: unterminated VIARULE {name}", path.display()))?;
                    if first.is_keyword("GENERATE") {
                        file.via_rules
                            .push(parse_generated_rule(&mut lexer, path, name)?);
                    } else {
                        lexer.push(first);
                        skip_named_metadata_group(&mut lexer, path, "VIARULE", Some(&name), false)?;
                    }
                }
                "SITE" | "LAYER" | "VIA" | "VIARULE" | "NONDEFAULTRULE" | "ARRAY" => {
                    let name = group_name(&mut lexer, path, &token.text)?;
                    skip_named_metadata_group(
                        &mut lexer,
                        path,
                        &token.text,
                        Some(&name),
                        token.is_keyword("NONDEFAULTRULE"),
                    )?;
                }
                "UNITS" if !parse_sites => {
                    if skip_library_units(&mut lexer, path)? {
                        break;
                    }
                }
                "UNITS" | "SPACING" | "IRDROP" | "PROPERTYDEFINITIONS" => {
                    skip_named_metadata_group(&mut lexer, path, &token.text, None, false)?;
                }
                "NOISETABLE" | "CORRECTIONTABLE" => {
                    lexer.skip_statement(|| {
                        format!("{}: unterminated {} header", path.display(), token.text)
                    })?;
                    skip_named_metadata_group(&mut lexer, path, &token.text, None, false)?;
                }
                "BEGINEXT" => {
                    lexer.skip_extension(|| format!("{}: unterminated BEGINEXT", path.display()))?
                }
                "END" => {
                    if lexer
                        .required(|| format!("{}: expected LIBRARY after END", path.display()))?
                        .is_keyword("LIBRARY")
                    {
                        break;
                    }
                    return value_error(format!("{}: expected END LIBRARY", path.display()));
                }
                ";" => (),
                _ => lexer.skip_statement(|| {
                    format!("{}: unterminated {} statement", path.display(), token.text)
                })?,
            }
        }
        Ok(file)
    };
    parse().map_err(|err| match err {
        LefError::Io(err) => io_error(path, err),
        err => err,
    })
}

/// The macro reader has historically accepted abbreviated LEFs with unit
/// declarations but no `END UNITS`. Follow complete unit statements in
/// either spelling and return the first following top-level declaration.
fn skip_library_units<R: Read>(lexer: &mut LefLexer<R>, path: &Path) -> LefResult<bool> {
    let missing = || format!("{}: unterminated UNITS statement", path.display());
    while let Some(token) = lexer.next()? {
        if token.is_keyword("END") {
            let end = lexer.required(missing)?;
            if end.is_keyword("UNITS") {
                return Ok(false);
            }
            if end.is_keyword("LIBRARY") {
                return Ok(true);
            }
            return value_error(format!(
                "{}: expected END UNITS, got END {}",
                path.display(),
                end.text
            ));
        }
        if [
            "TIME",
            "CAPACITANCE",
            "RESISTANCE",
            "POWER",
            "CURRENT",
            "VOLTAGE",
            "DATABASE",
            "FREQUENCY",
        ]
        .iter()
        .any(|name| token.is_keyword(name))
        {
            lexer.skip_statement(missing)?;
        } else {
            lexer.push(token);
            break;
        }
    }
    Ok(false)
}

pub(super) fn group_name<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    kind: &str,
) -> LefResult<String> {
    let missing = || format!("{}: expected name after {kind}", path.display());
    let token = lexer.required(missing)?;
    if token.is_keyword(";") {
        return value_error(missing());
    }
    Ok(token.text)
}

fn parse_site_body<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    name: String,
) -> LefResult<SiteData> {
    let ctx = || format!("{}: SITE {name} ", path.display());
    let mut size = None;
    loop {
        let token = lexer.required(|| format!("{}missing END", ctx()))?;
        if token.is_keyword("END") {
            lexer.consume_end_name(Some(&name))?;
            break;
        }
        if token.is_keyword("SIZE") {
            size = Some(parse_size(lexer, &ctx)?);
        } else {
            lexer.skip_statement(|| format!("{}unterminated {} statement", ctx(), token.text))?;
        }
    }
    let (width, height) = size.ok_or_else(|| LefError::Value(format!("{}missing SIZE", ctx())))?;
    Ok(SiteData {
        name,
        width,
        height,
    })
}

fn parse_layer_body<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    name: String,
) -> LefResult<LayerData> {
    let mut layer = LayerData::new(name);
    let layer_name = layer.name.clone();
    let ctx = || format!("{}: LAYER {layer_name} ", path.display());
    loop {
        let token = lexer.required(|| format!("{}missing END {layer_name}", ctx()))?;
        let key = token.text.to_ascii_uppercase();
        let missing = || format!("{}unterminated {key} statement", ctx());
        match key.as_str() {
            "END" => {
                let end = lexer.required(|| format!("{}expected END {layer_name}", ctx()))?;
                if end.text != layer_name {
                    return value_error(format!(
                        "{}expected END {layer_name}, got END {}",
                        ctx(),
                        end.text
                    ));
                }
                return Ok(layer);
            }
            "TYPE" | "DIRECTION" => {
                let value = lexer.required(missing)?;
                if value.is_keyword(";") {
                    return value_error(format!("{}missing {key} value", ctx()));
                }
                if key == "TYPE" {
                    layer.kind = LayerKind::from_lef(value.text);
                } else {
                    layer.direction = LayerDirection::from_lef(&value.text);
                }
                lexer.consume_statement(missing)?;
            }
            "PROPERTY" => loop {
                let property = lexer.required(missing)?;
                if property.is_keyword(";") {
                    break;
                }
                let value = lexer.required(missing)?;
                if value.is_keyword(";") {
                    break;
                }
                if property.is_keyword("LEF58_TYPE")
                    && let Some(subtype) = value.quoted_text().and_then(parse_lef58_type)
                {
                    layer.lef58_type = Some(subtype);
                } else if property.is_keyword("LEF58_CUTCLASS")
                    && let Some(text) = value.quoted_text()
                {
                    layer.cut_classes.extend(parse_lef58_cutclasses(text));
                }
            },
            "PITCH" | "OFFSET" => {
                let x = parse_number(lexer, &ctx, &key)?;
                let next = lexer.required(missing)?;
                let y = if next.is_keyword(";") {
                    x
                } else {
                    lexer.push(next);
                    let y = parse_number(lexer, &ctx, &key)?;
                    lexer.consume_statement(missing)?;
                    y
                };
                if key == "PITCH" {
                    (layer.pitch_x_um, layer.pitch_y_um) = (Some(x), Some(y));
                } else {
                    (layer.offset_x_um, layer.offset_y_um) = (Some(x), Some(y));
                }
            }
            "WIDTH" | "MINWIDTH" | "THICKNESS" => {
                let value = Some(parse_number(lexer, &ctx, &key)?);
                match key.as_str() {
                    "WIDTH" => layer.width_um = value,
                    "MINWIDTH" => layer.min_width_um = value,
                    _ => layer.thickness_um = value,
                }
                lexer.consume_statement(missing)?;
            }
            "SPACING" => {
                let value = parse_number(lexer, &ctx, "SPACING")?;
                if lexer.required(missing)?.is_keyword(";") {
                    layer.spacing_um.get_or_insert(value);
                } else {
                    lexer.skip_statement(missing)?;
                }
            }
            "SPACINGTABLE" => parse_spacing_table(lexer, &mut layer, &ctx)?,
            "MINIMUMCUT" => layer
                .minimum_cut_rules
                .push(parse_minimum_cut(lexer, &ctx)?),
            "RESISTANCE" => {
                let suffix = lexer.required(missing)?;
                if suffix.is_keyword("RPERSQ") {
                    let value = lexer.required(missing)?;
                    if value.is_keyword("PWL") {
                        lexer.skip_statement(missing)?;
                        continue;
                    }
                    lexer.push(value);
                    layer.sheet_resistance = Some(parse_number(lexer, &ctx, "RESISTANCE RPERSQ")?);
                } else {
                    lexer.push(suffix);
                    layer.cut_resistance = Some(parse_number(lexer, &ctx, "RESISTANCE")?);
                }
                lexer.consume_statement(missing)?;
            }
            "BEGINEXT" => lexer.skip_extension(missing)?,
            ";" => (),
            _ => lexer.skip_statement(missing)?,
        }
    }
}

fn parse_lef58_type(value: &str) -> Option<String> {
    let statement = value.split(';').next()?;
    let mut words = statement.split_ascii_whitespace();
    if !words.next()?.eq_ignore_ascii_case("TYPE") {
        return None;
    }
    let subtype = words.next()?;
    let subtype = subtype.split(';').next()?;
    if subtype.is_empty() {
        return None;
    }
    Some(subtype.to_ascii_uppercase())
}

fn parse_lef58_cutclasses(value: &str) -> Vec<CutClassData> {
    let mut classes = Vec::new();
    for statement in value.split(';') {
        let mut words = statement.split_ascii_whitespace();
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("CUTCLASS"))
        {
            continue;
        }
        let Some(name) = words.next() else {
            continue;
        };
        let mut width_um = None;
        let mut length_um = None;
        let mut rest = words;
        while let Some(word) = rest.next() {
            if word.eq_ignore_ascii_case("WIDTH") {
                width_um = rest.next().and_then(|token| token.parse::<f64>().ok());
            } else if word.eq_ignore_ascii_case("LENGTH") {
                length_um = rest.next().and_then(|token| token.parse::<f64>().ok());
            }
        }
        if let Some(width_um) = width_um.filter(|width| width.is_finite()) {
            classes.push(CutClassData {
                name: name.to_string(),
                width_um,
                length_um: length_um.filter(|length| length.is_finite()),
            });
        }
    }
    classes
}

/// Skip LEF technology sections. Recognize nested groups at statement
/// boundaries so their names cannot be mistaken for a top-level declaration.
fn skip_named_metadata_group<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    kind: &str,
    name: Option<&str>,
    end_name_optional: bool,
) -> LefResult<()> {
    let expected = name.unwrap_or(kind);
    let missing = || format!("{}: unterminated {kind} {expected}", path.display());
    let kind = kind.to_ascii_uppercase();
    loop {
        let token = lexer.required(missing)?;
        if token.is_keyword("END") {
            let end = lexer.required(missing)?;
            let matches = name.map_or_else(|| end.is_keyword(expected), |name| end.text == name);
            if matches {
                return Ok(());
            }
            if end_name_optional {
                lexer.push(end);
                return Ok(());
            }
            return value_error(format!(
                "{}: expected END {expected}, got END {}",
                path.display(),
                end.text,
            ));
        }
        if (kind == "VIA" && (token.is_keyword("DEFAULT") || token.is_keyword("GENERATED")))
            || (kind == "VIARULE" && (token.is_keyword("GENERATE") || token.is_keyword("DEFAULT")))
        {
            continue;
        }
        if (kind == "NONDEFAULTRULE" && (token.is_keyword("LAYER") || token.is_keyword("VIA")))
            || (kind == "ARRAY" && token.is_keyword("FLOORPLAN"))
        {
            let nested = group_name(lexer, path, &token.text)?;
            skip_named_metadata_group(lexer, path, &token.text, Some(&nested), false)?;
        } else if kind == "ARRAY" && token.is_keyword("DEFAULTCAP") {
            lexer.required(missing)?; // Number of entries.
            skip_named_metadata_group(lexer, path, "DEFAULTCAP", None, false)?;
        } else if kind == "NONDEFAULTRULE" && token.is_keyword("SPACING") {
            skip_named_metadata_group(lexer, path, "SPACING", None, false)?;
        } else if token.is_keyword("BEGINEXT") {
            lexer.skip_extension(missing)?;
        } else if !token.is_keyword(";") {
            lexer.skip_statement(missing)?;
        }
    }
}

/// Consume unrequested PIN, PORT, OBS, or DENSITY contents with the raw
/// statement skipper. A named PIN may contain nested bare-END PORTs.
fn skip_metadata_group<R: Read>(
    lexer: &mut LefLexer<R>,
    end_name: Option<&str>,
    ctx: &impl Fn() -> String,
) -> LefResult<()> {
    loop {
        let token = lexer.required(|| format!("{}missing END", ctx()))?;
        if token.is_keyword("END") {
            return lexer.consume_end_name(end_name);
        }
        if end_name.is_some() && token.is_keyword("PORT") {
            skip_metadata_group(lexer, None, ctx)?;
        } else if token.is_keyword("BEGINEXT") {
            lexer.skip_extension(|| format!("{}unterminated BEGINEXT", ctx()))?;
        } else if !token.is_keyword(";") {
            lexer.skip_statement(|| format!("{}unterminated {} statement", ctx(), token.text))?;
        }
    }
}

fn parse_macro_body<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    macro_name: &str,
    mode: MacroMode,
) -> LefResult<MacroData> {
    let ctx = || context(path, macro_name, None);
    let metadata = matches!(mode, MacroMode::Metadata { .. } | MacroMode::Targeted(_));
    let mut size = None;
    let mut origin_x = 0.0f64;
    let mut origin_y = 0.0f64;
    let mut class = None;
    let mut site = None;
    let mut pins: Vec<Arc<PinData>> = Vec::new();
    let mut pin_index: HashMap<String, usize> = HashMap::new();
    let mut obstructions = Vec::new();
    let mut deferred_pins = Vec::new();
    let mut deferred_obs = Vec::new();

    loop {
        let Some(token) = lexer.next()? else {
            return value_error(format!("{}missing END", ctx()));
        };
        if token.text.eq_ignore_ascii_case("END") {
            lexer.consume_end_name(Some(macro_name))?;
            break;
        }
        if token.text.eq_ignore_ascii_case("PIN") {
            let pin_name = lexer
                .required(|| format!("{}expected pin name after PIN", ctx()))?
                .text;
            match mode {
                MacroMode::Full
                | MacroMode::Metadata { include_pins: true }
                | MacroMode::Targeted(_) => {
                    let pin_mode = match mode {
                        MacroMode::Full => PinMode::Legacy,
                        MacroMode::Targeted(opts) => match opts.pin_geometry {
                            PinGeometryFilter::None => PinMode::Geometry(GeometryMode::Skip),
                            PinGeometryFilter::All => PinMode::Geometry(GeometryMode::Full),
                            PinGeometryFilter::PowerGroundOnly => PinMode::PowerGround,
                            PinGeometryFilter::MacroBlockOnly => {
                                PinMode::Geometry(block_geometry_mode(class.as_deref()))
                            }
                        },
                        _ => PinMode::Geometry(GeometryMode::Skip),
                    };
                    let (pin, deferred) =
                        parse_pin_body(lexer, path, macro_name, &pin_name, pin_mode)?;
                    if pin_index.contains_key(&pin.name) {
                        return value_error(format!("{}duplicate PIN {}", ctx(), pin.name));
                    }
                    if !deferred.is_empty() {
                        deferred_pins.push((pins.len(), deferred));
                    }
                    pin_index.insert(pin.name.clone(), pins.len());
                    pins.push(Arc::new(pin));
                }
                MacroMode::Dimensions => {
                    consume_group(lexer, Some(&pin_name), path, "PIN", &pin_name)?;
                }
                MacroMode::Metadata {
                    include_pins: false,
                } => {
                    skip_metadata_group(lexer, Some(&pin_name), &|| {
                        context(path, macro_name, Some(&pin_name))
                    })?;
                }
            }
            continue;
        }
        if token.text.eq_ignore_ascii_case("OBS") || token.text.eq_ignore_ascii_case("DENSITY") {
            if token.is_keyword("OBS")
                && let MacroMode::Targeted(opts) = mode
            {
                let obs_ctx = || format!("{}OBS: ", ctx());
                let geometry = match opts.parse_obs {
                    ObsFilter::None => GeometryMode::Skip,
                    ObsFilter::All => GeometryMode::Full,
                    ObsFilter::MacroBlockOnly => block_geometry_mode(class.as_deref()),
                };
                if let Some(obs) =
                    read_geometry_group(lexer, &obs_ctx, geometry, &mut deferred_obs)?
                {
                    obstructions.push(obs);
                }
            } else if metadata {
                skip_metadata_group(lexer, None, &|| format!("{}{}: ", ctx(), token.text))?;
            } else {
                consume_group(lexer, None, path, &token.text, macro_name)?;
            }
            continue;
        }
        if token.is_keyword("TIMING") {
            if metadata {
                skip_named_metadata_group(lexer, path, "TIMING", None, true)?;
            } else {
                consume_group(lexer, Some("TIMING"), path, "TIMING", macro_name)?;
            }
            continue;
        }
        if token.text.eq_ignore_ascii_case("ORIGIN") {
            origin_x = parse_number(lexer, &ctx, "ORIGIN x")?;
            origin_y = parse_number(lexer, &ctx, "ORIGIN y")?;
            lexer.consume_statement(|| format!("{}unterminated ORIGIN", ctx()))?;
            continue;
        }
        if token.text.eq_ignore_ascii_case("SIZE") {
            size = Some(parse_size(lexer, &ctx)?);
            continue;
        }
        if metadata {
            if token.is_keyword("CLASS") {
                class = Some(parse_class(lexer, &ctx)?);
                continue;
            }
            if token.is_keyword("SITE") && site.is_none() {
                let name = lexer.required(|| format!("{}expected SITE name", ctx()))?;
                if name.is_keyword(";") {
                    return value_error(format!("{}expected SITE name", ctx()));
                }
                site = Some(name.text);
            }
            if token.is_keyword("BEGINEXT") {
                lexer.skip_extension(|| format!("{}unterminated BEGINEXT", ctx()))?;
            } else {
                lexer
                    .skip_statement(|| format!("{}unterminated {} statement", ctx(), token.text))?;
            }
        } else {
            lexer
                .consume_statement(|| format!("{}unterminated {} statement", ctx(), token.text))?;
        }
    }

    if class.as_deref().is_some_and(is_block_class) {
        for (index, groups) in deferred_pins {
            let pin = Arc::get_mut(&mut pins[index]).expect("pin is owned by this macro");
            let pin_ctx = || context(path, macro_name, Some(&pin.name));
            for geometry in parse_captured_geometry(groups, &pin_ctx)? {
                pin.ports.push(Arc::new(geometry));
            }
        }
        if !deferred_obs.is_empty() {
            let obs_ctx = || format!("{}OBS: ", ctx());
            let mut prefix = parse_captured_geometry(deferred_obs, &obs_ctx)?;
            prefix.append(&mut obstructions);
            obstructions = prefix;
        }
    }
    // The reference parser accepts a macro without SIZE and reports 0 by 0.
    let (width, height) = size.unwrap_or((0.0, 0.0));
    Ok(MacroData {
        name: macro_name.to_string(),
        width,
        height,
        has_size: size.is_some(),
        origin_x,
        origin_y,
        class,
        site,
        pins,
        pin_index,
        obstructions,
    })
}

fn parse_size<R: Read>(
    lexer: &mut LefLexer<R>,
    ctx: &impl Fn() -> String,
) -> LefResult<(f64, f64)> {
    let width = parse_number(lexer, ctx, "SIZE width")?;
    let by = lexer.required(|| format!("{}expected BY in SIZE", ctx()))?;
    if !by.text.eq_ignore_ascii_case("BY") {
        return value_error(format!("{}expected BY in SIZE, got '{}'", ctx(), by.text));
    }
    let height = parse_number(lexer, ctx, "SIZE height")?;
    lexer.consume_statement(|| format!("{}unterminated SIZE", ctx()))?;
    Ok((width, height))
}

fn parse_class<R: Read>(lexer: &mut LefLexer<R>, ctx: &impl Fn() -> String) -> LefResult<String> {
    let missing = || format!("{}expected CLASS value", ctx());
    let first = lexer.required(missing)?;
    if first.is_keyword(";") {
        return value_error(missing());
    }
    let mut class = first.text;
    loop {
        let token = lexer.required(|| format!("{}unterminated CLASS", ctx()))?;
        if token.is_keyword(";") {
            class.make_ascii_uppercase();
            return Ok(class);
        }
        class.push(' ');
        class.push_str(&token.text);
    }
}

#[derive(Clone, Copy)]
enum GeometryMode {
    Skip,
    Full,
    Deferred,
}

#[derive(Clone, Copy)]
enum PinMode {
    Legacy,
    Geometry(GeometryMode),
    PowerGround,
}

fn is_block_class(class: &str) -> bool {
    matches!(
        class.split_ascii_whitespace().next(),
        Some("BLOCK" | "RING" | "PAD")
    )
}

fn block_geometry_mode(class: Option<&str>) -> GeometryMode {
    match class {
        Some(class) if is_block_class(class) => GeometryMode::Full,
        Some(_) => GeometryMode::Skip,
        None => GeometryMode::Deferred,
    }
}

fn read_geometry_group<R: Read>(
    lexer: &mut LefLexer<R>,
    ctx: &impl Fn() -> String,
    mode: GeometryMode,
    pending: &mut Vec<Vec<u8>>,
) -> LefResult<Option<PortData>> {
    match mode {
        GeometryMode::Skip => skip_metadata_group(lexer, None, ctx)?,
        GeometryMode::Full => return parse_geometry_group(lexer, ctx).map(Some),
        GeometryMode::Deferred => pending.push(capture_geometry_group(lexer, ctx)?),
    }
    Ok(None)
}

/// Preserve raw statements until their macro class or pin use is known.
fn capture_geometry_group<R: Read>(
    lexer: &mut LefLexer<R>,
    ctx: &impl Fn() -> String,
) -> LefResult<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let token = lexer.required(|| format!("{}missing END", ctx()))?;
        if token.is_keyword("END") {
            bytes.extend_from_slice(b"END");
            return Ok(bytes);
        }
        if token.is_keyword("BEGINEXT") {
            lexer.skip_extension(|| format!("{}unterminated BEGINEXT", ctx()))?;
        } else if !token.is_keyword(";") {
            bytes.extend_from_slice(token.text.as_bytes());
            bytes.push(b' ');
            lexer
                .lexer
                .read_until_semicolon(&mut bytes)
                .map_err(|err| {
                    if err.kind() == io::ErrorKind::UnexpectedEof {
                        LefError::Value(format!("{}unterminated {} statement", ctx(), token.text))
                    } else {
                        LefError::Io(err)
                    }
                })?;
            bytes.push(b';');
        }
    }
}

fn parse_captured_geometry(
    groups: Vec<Vec<u8>>,
    ctx: &impl Fn() -> String,
) -> LefResult<Vec<PortData>> {
    groups
        .into_iter()
        .map(|bytes| {
            let mut lexer = LefLexer {
                lexer: Lexer::with_buffer_limit(bytes.as_slice(), bytes.len()),
                pushed: None,
            };
            parse_geometry_group(&mut lexer, ctx)
        })
        .collect()
}

fn parse_geometry_group<R: Read>(
    lexer: &mut LefLexer<R>,
    ctx: &impl Fn() -> String,
) -> LefResult<PortData> {
    let mut data = PortData::default();
    let mut layer = None;
    loop {
        let token = lexer.required(|| format!("{}missing END", ctx()))?;
        let missing = || format!("{}unterminated {} statement", ctx(), token.text);
        if token.is_keyword("END") {
            return Ok(data);
        }
        if token.is_keyword("LAYER") {
            let name = lexer.required(|| format!("{}expected LAYER name", ctx()))?;
            if name.is_keyword(";") {
                return value_error(format!("{}expected LAYER name", ctx()));
            }
            layer = Some(name.text);
            lexer.skip_statement(missing)?;
        } else if token.is_keyword("RECT") || token.is_keyword("POLYGON") {
            let Some(layer) = layer.as_ref() else {
                return value_error(format!("{}{} appears before LAYER", ctx(), token.text));
            };
            let kind = if token.is_keyword("RECT") {
                "RECT"
            } else {
                "POLYGON"
            };
            let Some(shape) = parse_geometry(lexer, ctx, kind)? else {
                data.unsupported = true;
                continue;
            };
            if shape.points.is_empty() {
                let [x0, y0, x1, y1] = shape.bbox;
                data.rects.push(Arc::new(RectData {
                    layer: layer.clone(),
                    mask: shape.mask,
                    x0,
                    y0,
                    x1,
                    y1,
                }));
            } else {
                data.polygons.push(PolygonData {
                    layer: layer.clone(),
                    mask: shape.mask,
                    bbox: shape.bbox,
                    points: shape.points,
                });
            }
        } else if token.is_keyword("BEGINEXT") {
            lexer.skip_extension(missing)?;
        } else if !token.is_keyword(";") {
            data.unsupported |= token.is_keyword("PATH") || token.is_keyword("VIA");
            lexer.skip_statement(missing)?;
        }
    }
}

fn parse_pin_body<R: Read>(
    lexer: &mut LefLexer<R>,
    path: &Path,
    macro_name: &str,
    pin_name: &str,
    mode: PinMode,
) -> LefResult<(PinData, Vec<Vec<u8>>)> {
    let ctx = || context(path, macro_name, Some(pin_name));
    let mut direction: Option<String> = None;
    let mut use_kind: Option<String> = None;
    let mut ports: Vec<Arc<PortData>> = Vec::new();
    let mut deferred = Vec::new();

    loop {
        let Some(token) = lexer.next()? else {
            return value_error(format!("{}missing END", ctx()));
        };
        if token.text.eq_ignore_ascii_case("END") {
            lexer.consume_end_name(Some(pin_name))?;
            break;
        }
        if token.text.eq_ignore_ascii_case("PORT") {
            match mode {
                PinMode::Legacy => ports.push(Arc::new(parse_port_body(lexer, &ctx)?)),
                _ => {
                    let geometry = match mode {
                        PinMode::Geometry(geometry) => geometry,
                        PinMode::PowerGround => match use_kind.as_deref() {
                            Some("power" | "ground") => GeometryMode::Full,
                            Some(_) => GeometryMode::Skip,
                            None => GeometryMode::Deferred,
                        },
                        PinMode::Legacy => unreachable!(),
                    };
                    if let Some(port) = read_geometry_group(lexer, &ctx, geometry, &mut deferred)? {
                        ports.push(Arc::new(port));
                    }
                }
            }
            continue;
        }
        if token.text.eq_ignore_ascii_case("DIRECTION") {
            let value = lexer.required(|| format!("{}expected DIRECTION value", ctx()))?;
            direction = Some(value.text.to_ascii_lowercase());
            lexer.consume_statement(|| format!("{}unterminated DIRECTION", ctx()))?;
            continue;
        }
        if token.text.eq_ignore_ascii_case("USE") {
            let value = lexer.required(|| format!("{}expected USE value", ctx()))?;
            use_kind = Some(value.text.to_ascii_lowercase());
            lexer.consume_statement(|| format!("{}unterminated USE", ctx()))?;
            continue;
        }
        let missing = || format!("{}unterminated {} statement", ctx(), token.text);
        if matches!(mode, PinMode::Legacy) {
            lexer.consume_statement(missing)?;
        } else if token.is_keyword("BEGINEXT") {
            lexer.skip_extension(missing)?;
        } else {
            lexer.skip_statement(missing)?;
        }
    }

    if matches!(mode, PinMode::PowerGround) && !deferred.is_empty() {
        let groups = std::mem::take(&mut deferred);
        if matches!(use_kind.as_deref(), Some("power" | "ground")) {
            let mut prefix: Vec<_> = parse_captured_geometry(groups, &ctx)?
                .into_iter()
                .map(Arc::new)
                .collect();
            prefix.append(&mut ports);
            ports = prefix;
        }
    }
    Ok((
        PinData {
            name: pin_name.to_string(),
            direction,
            use_kind,
            ports,
        },
        deferred,
    ))
}

fn parse_port_body<R: Read, F: Fn() -> String>(
    lexer: &mut LefLexer<R>,
    ctx: &F,
) -> LefResult<PortData> {
    let mut layer: Option<String> = None;
    let mut rects: Vec<Arc<RectData>> = Vec::new();
    let mut polygons: Vec<PolygonData> = Vec::new();
    let mut unsupported = false;

    loop {
        let Some(token) = lexer.next()? else {
            return value_error(format!("{}PORT missing END", ctx()));
        };
        if token.text.eq_ignore_ascii_case("END") {
            break;
        }
        if token.text.eq_ignore_ascii_case("LAYER") {
            let value = lexer.required(|| format!("{}expected LAYER name", ctx()))?;
            layer = Some(value.text);
            lexer.consume_statement(|| format!("{}unterminated LAYER", ctx()))?;
            continue;
        }
        if token.text.eq_ignore_ascii_case("RECT") {
            let Some(layer_name) = layer.as_deref() else {
                return value_error(format!("{}RECT appears before LAYER", ctx()));
            };
            let mut first = lexer.required(|| format!("{}truncated RECT", ctx()))?;
            if first.text.eq_ignore_ascii_case("MASK") {
                let _mask = lexer.required(|| format!("{}expected RECT MASK number", ctx()))?;
                first = lexer.required(|| format!("{}truncated RECT", ctx()))?;
            }
            if first.text.eq_ignore_ascii_case("ITERATE") {
                unsupported = true;
                lexer.consume_statement(|| format!("{}unterminated RECT", ctx()))?;
                continue;
            }
            let (x0, y0) = parse_rect_point(lexer, first, ctx)?;
            let first = lexer.required(|| format!("{}truncated RECT", ctx()))?;
            let (x1, y1) = parse_rect_point(lexer, first, ctx)?;
            lexer.consume_statement(|| format!("{}unterminated RECT", ctx()))?;
            rects.push(Arc::new(RectData {
                layer: layer_name.to_string(),
                mask: None,
                x0: x0.min(x1),
                y0: y0.min(y1),
                x1: x0.max(x1),
                y1: y0.max(y1),
            }));
            continue;
        }
        if token.text.eq_ignore_ascii_case("POLYGON") {
            let Some(layer_name) = layer.as_deref() else {
                return value_error(format!("{}POLYGON appears before LAYER", ctx()));
            };
            let Some(shape) = parse_geometry(lexer, ctx, "POLYGON")? else {
                unsupported = true;
                continue;
            };
            polygons.push(PolygonData {
                layer: layer_name.to_string(),
                mask: shape.mask,
                bbox: shape.bbox,
                points: shape.points,
            });
            continue;
        }
        if token.text.eq_ignore_ascii_case("PATH") || token.text.eq_ignore_ascii_case("VIA") {
            unsupported = true;
            lexer.consume_statement(|| format!("{}unterminated {}", ctx(), token.text))?;
            continue;
        }
        lexer.consume_statement(|| format!("{}unterminated {} statement", ctx(), token.text))?;
    }

    Ok(PortData {
        rects,
        polygons,
        unsupported,
    })
}

/// Skip a group without allocating its contents, tracking nested groups so the
/// terminating `END` is matched at the right level.
fn consume_group<R: Read>(
    lexer: &mut LefLexer<R>,
    end_name: Option<&str>,
    path: &Path,
    kind: &str,
    label: &str,
) -> LefResult<()> {
    loop {
        let Some(token) = lexer.next()? else {
            return value_error(format!("{}: unterminated {kind} {label}", path.display()));
        };
        if token.text.eq_ignore_ascii_case("END") {
            lexer.consume_end_name(end_name)?;
            return Ok(());
        }
        if token.text.eq_ignore_ascii_case("PIN") {
            let pin_name = lexer
                .required(|| format!("{}: expected pin name after PIN", path.display()))?
                .text;
            consume_group(lexer, Some(&pin_name), path, "PIN", &pin_name)?;
            continue;
        }
        if token.text.eq_ignore_ascii_case("PORT")
            || token.text.eq_ignore_ascii_case("OBS")
            || token.text.eq_ignore_ascii_case("DENSITY")
        {
            consume_group(lexer, None, path, &token.text, label)?;
            continue;
        }
        lexer.consume_statement(|| {
            format!(
                "{}: unterminated {} statement in {kind} {label}",
                path.display(),
                token.text
            )
        })?;
    }
}

pub(super) fn parse_number<R: Read, F: Fn() -> String>(
    lexer: &mut LefLexer<R>,
    ctx: &F,
    what: &str,
) -> LefResult<f64> {
    let token = lexer.required(|| format!("{}expected {what}", ctx()))?;
    parse_number_token(lexer, token, ctx, what)
}

pub(super) fn parse_number_token<R: Read, F: Fn() -> String>(
    lexer: &mut LefLexer<R>,
    mut token: Token,
    ctx: &F,
    what: &str,
) -> LefResult<f64> {
    // The shared lexer treats '+' as a DEF delimiter. In a LEF number it
    // can also be an exponent sign adjacent to the mantissa's E.
    if token.text.ends_with(['E', 'e'])
        && let Some(exponent) = lexer.next()?
    {
        if exponent.offset == token.offset + token.text.len() as u64
            && exponent.text.starts_with('+')
        {
            token.text.push_str(&exponent.text);
        } else {
            lexer.push(exponent);
        }
    }
    match token.text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(value),
        _ => value_error(format!("{}invalid {what}: '{}'", ctx(), token.text)),
    }
}

fn parse_rect_coordinate<R: Read, F: Fn() -> String>(
    lexer: &mut LefLexer<R>,
    ctx: &F,
) -> LefResult<f64> {
    let token = lexer.required(|| format!("{}truncated RECT", ctx()))?;
    parse_coordinate(&token, ctx)
}
/// Read one PORT `RECT` point, written either `x y` or `( x y )`.
fn parse_rect_point<R: Read, F: Fn() -> String>(
    lexer: &mut LefLexer<R>,
    first: Token,
    ctx: &F,
) -> LefResult<(f64, f64)> {
    if first.text == "(" {
        let x = parse_rect_coordinate(lexer, ctx)?;
        let y = parse_rect_coordinate(lexer, ctx)?;
        let close = lexer.required(|| format!("{}truncated RECT", ctx()))?;
        if close.text != ")" {
            return value_error(format!("{}expected ')' in RECT", ctx()));
        }
        Ok((x, y))
    } else {
        Ok((
            parse_coordinate(&first, ctx)?,
            parse_rect_coordinate(lexer, ctx)?,
        ))
    }
}

fn parse_coordinate<F: Fn() -> String>(token: &Token, ctx: &F) -> LefResult<f64> {
    match token.text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(value),
        _ => value_error(format!(
            "{}malformed RECT coordinate '{}'",
            ctx(),
            token.text
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempfile_path() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "{}_{}_cell_lef_test.lef",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn parse_str(text: &str) -> LibraryData {
        let path = tempfile_path();
        std::fs::write(&path, text).unwrap();
        let result = parse_library(std::slice::from_ref(&path), None, true);
        std::fs::remove_file(&path).unwrap();
        result.unwrap()
    }

    const BUF: &str = "MACRO BUF\n  ORIGIN -0.5 0.25 ;\n  SIZE 5.76 BY 3.33 ;\n  PIN A\n    DIRECTION INPUT ;\n    USE SIGNAL ;\n    PORT\n      LAYER li1 ;\n      RECT 0.125 1.35 1.43 1.78 ;\n    END\n  END A\n  OBS\n    LAYER met1 ;\n    RECT 0 0 1 1 ;\n  END\nEND BUF\n";

    #[test]
    fn parses_macro_geometry_in_microns() {
        let library = parse_str(BUF);
        let macro_data = &library.macros[0];
        assert_eq!(macro_data.name, "BUF");
        assert_eq!(macro_data.width, 5.76);
        assert_eq!(macro_data.height, 3.33);
        assert_eq!(macro_data.origin_x, -0.5);
        assert_eq!(macro_data.origin_y, 0.25);
    }

    #[test]
    fn parses_pin_ports_and_skips_obs() {
        let library = parse_str(BUF);
        let pin = &library.macros[0].pins[0];
        assert_eq!(pin.name, "A");
        assert_eq!(pin.direction.as_deref(), Some("input"));
        assert_eq!(pin.use_kind.as_deref(), Some("signal"));
        let rect = &pin.ports[0].rects[0];
        assert_eq!(rect.layer, "li1");
        assert_eq!(
            (rect.x0, rect.y0, rect.x1, rect.y1),
            (0.125, 1.35, 1.43, 1.78)
        );
        assert!(!pin.ports[0].unsupported);
    }

    #[test]
    fn normalizes_reversed_rect_coordinates() {
        let library = parse_str(
            "MACRO M\n SIZE 1 BY 1 ;\n PIN P\n  PORT\n   LAYER li1 ;\n   RECT 2 3 1 0 ;\n  END\n END P\nEND M\n",
        );
        let rect = &library.macros[0].pins[0].ports[0].rects[0];
        assert_eq!((rect.x0, rect.y0, rect.x1, rect.y1), (1.0, 0.0, 2.0, 3.0));
    }

    #[test]
    fn flags_unsupported_geometry_without_dropping_rects() {
        let library = parse_str(
            "MACRO M\n SIZE 1 BY 1 ;\n PIN P\n  PORT\n   LAYER li1 ;\n   POLYGON 0 0 1 0 1 1 ;\n   RECT 0 0 1 1 ;\n  END\n END P\nEND M\n",
        );
        let port = &library.macros[0].pins[0].ports[0];
        assert!(!port.unsupported);
        assert_eq!(port.rects.len(), 1);
        assert_eq!(port.polygons.len(), 1);
        assert_eq!(
            port.polygons[0].points,
            [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)]
        );
    }

    #[test]
    fn reports_rect_before_layer_with_context() {
        let path = tempfile_path();
        std::fs::write(
            &path,
            "MACRO BUF\n SIZE 1 BY 1 ;\n PIN A\n  PORT\n   RECT 0 0 1 1 ;\n  END\n END A\nEND BUF\n",
        )
        .unwrap();
        let err = parse_library(std::slice::from_ref(&path), None, true).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        let message = err.to_string();
        assert!(
            message.contains("MACRO BUF PIN A: RECT appears before LAYER"),
            "{message}"
        );
    }

    #[test]
    fn last_duplicate_macro_wins() {
        let library = parse_str("MACRO M\n SIZE 1 BY 1 ;\nEND M\nMACRO M\n SIZE 2 BY 2 ;\nEND M\n");
        assert_eq!(library.macros.len(), 1);
        assert_eq!(library.macros[0].width, 2.0);
        assert_eq!(library.duplicates, vec!["M".to_string()]);
    }

    #[test]
    fn macro_filter_skips_unselected_bodies() {
        let path = tempfile_path();
        std::fs::write(
            &path,
            "MACRO KEEP\n SIZE 1 BY 1 ;\nEND KEEP\nMACRO DROP\n SIZE 2 BY 2 ;\n PIN P\n  PORT\n   LAYER li1 ;\n   RECT 0 0 1 1 ;\n  END\n END P\nEND DROP\n",
        )
        .unwrap();
        let wanted: HashSet<String> = HashSet::from(["KEEP".to_string()]);
        let library = parse_library(std::slice::from_ref(&path), Some(&wanted), true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(library.macros.len(), 1);
        assert_eq!(library.macros[0].name, "KEEP");
    }
}

// ---------------------------------------------------------------------------
// Public Rust API
// ---------------------------------------------------------------------------

/// Read cell macros, pin metadata, and supported pin-port geometry from plain
/// or gzipped LEF files. Files parse in parallel and merge in path order.
/// Duplicate macros use the last definition. An empty path list yields an
/// empty library.
///
/// All dimensions and coordinates are in LEF microns. Pass the same library to
/// [`crate::def::scan_instance_bboxes_with_library`] to scan a DEF using that
/// design's database units.
///
/// ```no_run
/// use std::path::{Path, PathBuf};
/// use open_eda_file_tools_core::{def, lef};
///
/// # fn main() -> Result<(), open_eda_file_tools_core::Error> {
/// let library = lef::parse_cell_lef(&[PathBuf::from("cells.lef")])?;
/// if let Some(cell) = library.macro_by_name("BUF") {
///     for pin in cell.pins() {
///         println!("{} {:?} {:?}", pin.name, pin.direction, pin.use_kind);
///     }
/// }
/// for bbox in def::scan_instance_bboxes_with_library(Path::new("chip.def"), &library)? {
///     println!("{:?}", bbox?);
/// }
/// # Ok(())
/// # }
/// ```
pub fn parse_cell_lef(paths: &[PathBuf]) -> Result<LibraryData, crate::Error> {
    Ok(parse_library(paths, None, true)?)
}

/// Read macro sizes, origins, classes and site names, plus top-level site
/// dimensions and technology layers. All dimensions are in microns.
///
/// With `include_pins`, collect pin names, directions and uses. Pin ports are
/// empty. With `include_pins` set to `false`, skip the pin bodies.
///
/// Files parse in parallel under the process-wide thread limit. The merge and
/// error order follow `paths`; the last macro or site definition wins and
/// keeps its first-seen position. The first declaration of each layer wins,
/// and the layer stack follows declaration order. An empty path list yields
/// an empty library.
pub fn parse_cell_lef_metadata(
    paths: &[PathBuf],
    include_pins: bool,
) -> Result<LibraryData, crate::Error> {
    Ok(parse_metadata_library(
        paths,
        MacroMode::Metadata { include_pins },
        None,
        true,
        true,
        false,
    )?)
}

/// Read LEF paths in order and collect the selected technology and cell geometry.
///
/// Site, macro and pin metadata are collected in every mode. Vias use microns,
/// and fixed-via layer roles are available when their layers are in the collected
/// technology stack. Polygon vertices are preserved in declaration order.
///
/// Files parse in parallel under the process-wide thread limit. The merge
/// follows path order. Later macros, sites, vias and generating rules replace
/// earlier entries by name while retaining their first-seen positions. The
/// first layer declaration supplies the layer's metadata and stack position.
pub fn parse_lef_with_options(
    paths: &[PathBuf],
    opts: &LefParseOptions,
) -> Result<LibraryData, crate::Error> {
    Ok(parse_metadata_library(
        paths,
        MacroMode::Targeted(*opts),
        None,
        true,
        opts.parse_layers,
        opts.parse_vias,
    )?)
}

fn parse_metadata_library(
    paths: &[PathBuf],
    mode: MacroMode,
    selection: Option<&HashSet<String>>,
    parse_sites: bool,
    parse_layers: bool,
    parse_vias: bool,
) -> LefResult<LibraryData> {
    let mut library = LibraryData::default();
    let files = parse_lef_files(paths, |path| {
        parse_metadata_file(path, mode, selection, parse_sites, parse_layers, parse_vias)
    });
    for file in files {
        let file = file?;
        for data in file.macros {
            library.insert(data);
        }
        for site in file.sites {
            library.insert_site(site);
        }
        for layer in file.layers {
            library.layer_stack.insert(layer).map_err(LefError::Value)?;
        }
        for via in file.vias {
            let index = *library
                .via_index
                .entry(via.name.clone())
                .or_insert(library.vias.len());
            if index == library.vias.len() {
                library.vias.push(via);
            } else {
                library.vias[index] = via;
            }
        }
        for rule in file.via_rules {
            let index = *library
                .via_rule_index
                .entry(rule.name.clone())
                .or_insert(library.via_rules.len());
            if index == library.via_rules.len() {
                library.via_rules.push(rule);
            } else {
                library.via_rules[index] = rule;
            }
        }
    }
    for via in &mut library.vias {
        via.resolve_fixed_layers(&library.layer_stack);
    }
    for rule in &mut library.via_rules {
        rule.order_routing_layers(&library.layer_stack);
    }
    Ok(library)
}

/// A LEF macro's size in microns (`SIZE w BY h`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacroSize {
    pub width_um: f64,
    pub height_um: f64,
}

/// Parse `paths` in order and return every macro's size in microns. The last
/// definition of a duplicated macro wins.
pub fn macro_sizes(paths: &[PathBuf]) -> Result<HashMap<String, MacroSize>, crate::Error> {
    let library = parse_library(paths, None, false)?;
    Ok(library
        .macros
        .iter()
        .map(|item| {
            (
                item.name.clone(),
                MacroSize {
                    width_um: item.width,
                    height_um: item.height,
                },
            )
        })
        .collect())
}
