//! Python classes over the core cell-LEF model.

use pyo3::exceptions::{PyKeyError, PyTypeError, PyValueError};
use pyo3::prelude::*;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use open_eda_file_tools_core::lef::{
    LayerData, LayerDirection, LayerKind, LefError, LibraryData, MacroData, PinData, PortData,
    RectData, ViaDef, ViaGeometry, parse_library_with_technology,
};

fn lef_error_to_py(err: LefError) -> PyErr {
    match err {
        LefError::Io(err) => PyErr::from(err),
        LefError::Value(msg) => PyValueError::new_err(msg),
    }
}

/// Render an optional string the way Python's own `repr` would.
fn optional_repr(value: Option<&str>) -> String {
    match value {
        Some(text) => format!("{text:?}"),
        None => "None".to_string(),
    }
}

#[pyclass(frozen, name = "LefRect", module = "lef_tools")]
pub struct LefRect {
    inner: Arc<RectData>,
}

#[pymethods]
impl LefRect {
    #[getter]
    fn layer(&self) -> String {
        self.inner.layer.clone()
    }

    #[getter]
    fn x0_microns(&self) -> f64 {
        self.inner.x0
    }

    #[getter]
    fn y0_microns(&self) -> f64 {
        self.inner.y0
    }

    #[getter]
    fn x1_microns(&self) -> f64 {
        self.inner.x1
    }

    #[getter]
    fn y1_microns(&self) -> f64 {
        self.inner.y1
    }

    fn __repr__(&self) -> String {
        format!(
            "LefRect(layer={:?}, x0_microns={}, y0_microns={}, x1_microns={}, y1_microns={})",
            self.inner.layer, self.inner.x0, self.inner.y0, self.inner.x1, self.inner.y1
        )
    }
}

#[pyclass(frozen, name = "LefPort", module = "lef_tools")]
pub struct LefPort {
    inner: Arc<PortData>,
}

#[pymethods]
impl LefPort {
    fn rects(&self) -> Vec<LefRect> {
        self.inner
            .rects
            .iter()
            .map(|rect| LefRect {
                inner: Arc::clone(rect),
            })
            .collect()
    }

    #[getter]
    fn has_unsupported_geometry(&self) -> bool {
        self.inner.unsupported
    }

    fn __repr__(&self) -> String {
        format!(
            "LefPort(rects={}, has_unsupported_geometry={})",
            self.inner.rects.len(),
            if self.inner.unsupported {
                "True"
            } else {
                "False"
            }
        )
    }
}

#[pyclass(frozen, name = "LefPin", module = "lef_tools")]
pub struct LefPin {
    inner: Arc<PinData>,
}

#[pymethods]
impl LefPin {
    #[getter]
    fn name(&self) -> String {
        self.inner.name.clone()
    }

    #[getter]
    fn direction(&self) -> Option<String> {
        self.inner.direction.clone()
    }

    #[getter]
    #[pyo3(name = "use")]
    fn use_kind(&self) -> Option<String> {
        self.inner.use_kind.clone()
    }

    fn ports(&self) -> Vec<LefPort> {
        self.inner
            .ports
            .iter()
            .map(|port| LefPort {
                inner: Arc::clone(port),
            })
            .collect()
    }

    fn __repr__(&self) -> String {
        format!(
            "LefPin(name={:?}, direction={}, use={}, ports={})",
            self.inner.name,
            optional_repr(self.inner.direction.as_deref()),
            optional_repr(self.inner.use_kind.as_deref()),
            self.inner.ports.len()
        )
    }
}

#[pyclass(frozen, name = "LefMacro", module = "lef_tools")]
pub struct LefMacro {
    inner: Arc<MacroData>,
}

#[pymethods]
impl LefMacro {
    #[getter]
    fn name(&self) -> String {
        self.inner.name.clone()
    }

    #[getter]
    fn width_microns(&self) -> f64 {
        self.inner.width
    }

    #[getter]
    fn height_microns(&self) -> f64 {
        self.inner.height
    }
    #[getter]
    fn has_size(&self) -> bool {
        self.inner.has_size
    }

    #[getter]
    fn origin_x_microns(&self) -> f64 {
        self.inner.origin_x
    }

    #[getter]
    fn origin_y_microns(&self) -> f64 {
        self.inner.origin_y
    }

    fn pin_names(&self) -> Vec<String> {
        self.inner
            .pins()
            .iter()
            .map(|pin| pin.name.clone())
            .collect()
    }

    fn pins(&self) -> Vec<LefPin> {
        self.inner
            .pins()
            .iter()
            .map(|pin| LefPin {
                inner: Arc::clone(pin),
            })
            .collect()
    }

    fn pin(&self, name: &str) -> PyResult<LefPin> {
        match self.inner.pin(name) {
            Some(pin) => Ok(LefPin {
                inner: Arc::clone(pin),
            }),
            None => Err(PyKeyError::new_err(name.to_string())),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "LefMacro(name={:?}, width_microns={}, height_microns={}, pins={})",
            self.inner.name,
            self.inner.width,
            self.inner.height,
            self.inner.pins().len()
        )
    }
}

/// One technology layer in LEF stack order.
#[pyclass(frozen, get_all, module = "lef_tools")]
pub struct LefLayer {
    name: String,
    kind: String,
    lef58_type: Option<String>,
    stack_index: u16,
    routing_order: Option<u16>,
    cut_order: Option<u16>,
    direction: Option<&'static str>,
    width_um: Option<f64>,
    min_width_um: Option<f64>,
    pitch_x_um: Option<f64>,
    pitch_y_um: Option<f64>,
    offset_x_um: Option<f64>,
    offset_y_um: Option<f64>,
    spacing_um: Option<f64>,
    sheet_resistance: Option<f64>,
    cut_resistance: Option<f64>,
    thickness_um: Option<f64>,
}

impl From<&LayerData> for LefLayer {
    fn from(layer: &LayerData) -> Self {
        let kind = match &layer.kind {
            LayerKind::Routing => "ROUTING",
            LayerKind::Cut => "CUT",
            LayerKind::Masterslice => "MASTERSLICE",
            LayerKind::Overlap => "OVERLAP",
            LayerKind::Implant => "IMPLANT",
            LayerKind::Other(value) => value,
        };
        let direction = layer.direction.map(|direction| match direction {
            LayerDirection::Horizontal => "HORIZONTAL",
            LayerDirection::Vertical => "VERTICAL",
            LayerDirection::Diag45 => "DIAG45",
            LayerDirection::Diag135 => "DIAG135",
        });
        Self {
            name: layer.name.clone(),
            kind: kind.to_owned(),
            lef58_type: layer.lef58_type.clone(),
            stack_index: layer.stack_index,
            routing_order: layer.routing_order,
            cut_order: layer.cut_order,
            direction,
            width_um: layer.width_um,
            min_width_um: layer.min_width_um,
            pitch_x_um: layer.pitch_x_um,
            pitch_y_um: layer.pitch_y_um,
            offset_x_um: layer.offset_x_um,
            offset_y_um: layer.offset_y_um,
            spacing_um: layer.spacing_um,
            sheet_resistance: layer.sheet_resistance,
            cut_resistance: layer.cut_resistance,
            thickness_um: layer.thickness_um,
        }
    }
}

/// A via rectangle or polygon, in LEF microns.
#[pyclass(frozen, get_all, skip_from_py_object, module = "lef_tools")]
#[derive(Clone)]
pub struct LefViaGeometry {
    mask: Option<u8>,
    bbox: (f64, f64, f64, f64),
    points: Vec<(f64, f64)>,
}

impl From<&ViaGeometry> for LefViaGeometry {
    fn from(shape: &ViaGeometry) -> Self {
        let [x0, y0, x1, y1] = shape.bbox;
        Self {
            mask: shape.mask,
            bbox: (x0, y0, x1, y1),
            points: shape.points.clone(),
        }
    }
}

/// Shapes declared on one layer of a via.
#[pyclass(frozen, get_all, module = "lef_tools")]
pub struct LefViaLayer {
    name: String,
    shapes: Vec<LefViaGeometry>,
}

/// Compact representation of a generated array of cuts, in LEF microns.
#[pyclass(frozen, get_all, module = "lef_tools")]
pub struct LefViaCutArray {
    cut_layer: String,
    rows: u32,
    cols: u32,
    cut_w: f64,
    cut_h: f64,
    pitch_x: f64,
    pitch_y: f64,
    first_center_x: f64,
    first_center_y: f64,
}

/// One fixed or generated technology via.
#[pyclass(frozen, module = "lef_tools")]
pub struct LefVia {
    library: Arc<LibraryData>,
    index: usize,
}

impl LefVia {
    fn data(&self) -> &ViaDef {
        &self.library.vias()[self.index]
    }
}

#[pymethods]
impl LefVia {
    #[getter]
    fn name(&self) -> &str {
        &self.data().name
    }

    #[getter]
    fn is_default(&self) -> bool {
        self.data().is_default
    }

    #[getter]
    fn rule(&self) -> Option<&str> {
        self.data().rule.as_deref()
    }

    #[getter]
    fn resistance(&self) -> Option<f64> {
        self.data().resistance
    }

    #[getter]
    fn pattern(&self) -> Option<&str> {
        self.data().pattern.as_deref()
    }

    #[getter]
    fn layers(&self) -> Vec<LefViaLayer> {
        self.data()
            .layers
            .iter()
            .map(|layer| LefViaLayer {
                name: layer.name.clone(),
                shapes: layer.shapes.iter().map(LefViaGeometry::from).collect(),
            })
            .collect()
    }

    #[getter]
    fn cut_array(&self) -> Option<LefViaCutArray> {
        self.data().cut_array.as_ref().map(|array| LefViaCutArray {
            cut_layer: array.cut_layer.clone(),
            rows: array.rows,
            cols: array.cols,
            cut_w: array.cut_w,
            cut_h: array.cut_h,
            pitch_x: array.pitch_x,
            pitch_y: array.pitch_y,
            first_center_x: array.first_center_x,
            first_center_y: array.first_center_y,
        })
    }

    #[getter]
    fn bot_routing_layer(&self) -> Option<&str> {
        self.data().bot_routing_layer.as_deref()
    }

    #[getter]
    fn cut_layer(&self) -> Option<&str> {
        self.data().cut_layer.as_deref()
    }

    #[getter]
    fn top_routing_layer(&self) -> Option<&str> {
        self.data().top_routing_layer.as_deref()
    }
}

#[pyclass(frozen, name = "LefLibrary", module = "lef_tools")]
pub struct LefLibrary {
    inner: Arc<LibraryData>,
}

#[pymethods]
impl LefLibrary {
    fn macro_names(&self) -> Vec<String> {
        self.inner
            .macros()
            .iter()
            .map(|item| item.name.clone())
            .collect()
    }

    fn macros(&self) -> Vec<LefMacro> {
        self.inner
            .macros()
            .iter()
            .map(|item| LefMacro {
                inner: Arc::clone(item),
            })
            .collect()
    }

    #[pyo3(name = "macro")]
    fn get_macro(&self, name: &str) -> PyResult<LefMacro> {
        match self.inner.macro_by_name(name) {
            Some(cell) => Ok(LefMacro {
                inner: Arc::clone(cell),
            }),
            None => Err(PyKeyError::new_err(name.to_string())),
        }
    }

    fn duplicate_macro_names(&self) -> Vec<String> {
        self.inner.duplicate_macro_names().to_vec()
    }

    /// Technology layers in first-declaration stack order.
    fn layers(&self) -> Vec<LefLayer> {
        self.inner.layers().iter().map(LefLayer::from).collect()
    }

    /// Look up a technology layer by its case-sensitive name.
    fn layer(&self, name: &str) -> PyResult<LefLayer> {
        self.inner
            .layer(name)
            .map(LefLayer::from)
            .ok_or_else(|| PyKeyError::new_err(name.to_owned()))
    }

    /// Technology vias in first-seen order.
    fn vias(&self) -> Vec<LefVia> {
        (0..self.inner.vias().len())
            .map(|index| LefVia {
                library: Arc::clone(&self.inner),
                index,
            })
            .collect()
    }

    fn __repr__(&self) -> String {
        format!("LefLibrary(macros={})", self.inner.macros().len())
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn extract_paths(paths: &Bound<'_, PyAny>) -> PyResult<Vec<PathBuf>> {
    if let Ok(single) = paths.extract::<PathBuf>() {
        return Ok(vec![single]);
    }
    paths.extract::<Vec<PathBuf>>().map_err(|_| {
        PyTypeError::new_err("paths must be a path or a sequence of paths".to_string())
    })
}

#[pyfunction]
#[pyo3(signature = (paths, *, macros = None))]
pub fn parse_lef(
    py: Python<'_>,
    paths: &Bound<'_, PyAny>,
    macros: Option<Vec<String>>,
) -> PyResult<LefLibrary> {
    let paths = extract_paths(paths)?;
    if paths.is_empty() {
        return Err(PyValueError::new_err("no LEF paths given"));
    }
    let selection: Option<HashSet<String>> = macros.map(|names| names.into_iter().collect());
    let data = py
        .detach(|| parse_library_with_technology(&paths, selection.as_ref()))
        .map_err(lef_error_to_py)?;
    Ok(LefLibrary {
        inner: Arc::new(data),
    })
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<LefLibrary>()?;
    m.add_class::<LefLayer>()?;
    m.add_class::<LefVia>()?;
    m.add_class::<LefViaLayer>()?;
    m.add_class::<LefViaGeometry>()?;
    m.add_class::<LefViaCutArray>()?;
    m.add_class::<LefMacro>()?;
    m.add_class::<LefPin>()?;
    m.add_class::<LefPort>()?;
    m.add_class::<LefRect>()?;
    m.add_function(wrap_pyfunction!(parse_lef, m)?)?;
    Ok(())
}
