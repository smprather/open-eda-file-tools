//! Share immutable grids and metadata within one parsed library.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use hashbrown::{Equivalent, HashSet};

use crate::def::{FastHashMap, FxBuildHasher};

use super::{TimingTableData, visit_cell_tables};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct TableText {
    pub(super) name: String,
    pub(super) sigma_type: Option<String>,
    pub(super) template: Option<String>,
    pub(super) axis_vars: [Option<String>; 3],
}

pub(super) type Grid = [Arc<[f64]>; 3];

struct AxisKey(Arc<[f64]>);
struct AxisView<'a>(&'a [f64]);

impl PartialEq for AxisKey {
    fn eq(&self, other: &Self) -> bool {
        AxisView(&self.0).equivalent(other)
    }
}

impl Eq for AxisKey {}

impl Hash for AxisKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        AxisView(&self.0).hash(state);
    }
}

impl Hash for AxisView<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for value in self.0 {
            state.write_u64(value.to_bits());
        }
    }
}

impl Equivalent<AxisKey> for AxisView<'_> {
    fn equivalent(&self, key: &AxisKey) -> bool {
        self.0.len() == key.0.len()
            && self
                .0
                .iter()
                .zip(key.0.iter())
                .all(|(a, b)| a.to_bits() == b.to_bits())
    }
}

#[derive(Default)]
pub(super) struct Interner {
    axes: HashSet<AxisKey, FxBuildHasher>,
    grids: FastHashMap<[*const f64; 3], Arc<Grid>>,
    text: HashSet<Arc<TableText>, FxBuildHasher>,
    empty: Arc<[f64]>,
}

impl Interner {
    fn axis(&mut self, values: &mut Vec<f64>) -> Arc<[f64]> {
        if values.is_empty() {
            return Arc::clone(&self.empty);
        }
        if let Some(axis) = self.axes.get(&AxisView(values)) {
            *values = Vec::new();
            return Arc::clone(&axis.0);
        }
        let axis = Arc::<[f64]>::from(std::mem::take(values));
        self.axes.insert(AxisKey(Arc::clone(&axis)));
        axis
    }

    pub(super) fn tables(&mut self, tables: &mut [TimingTableData]) {
        for table in tables {
            if table.shared_text.is_some() {
                continue;
            }
            let text = TableText {
                name: std::mem::take(&mut table.name),
                sigma_type: table.sigma_type.take(),
                template: table.template.take(),
                axis_vars: std::mem::take(&mut table.axis_vars),
            };
            table.shared_text = Some(match self.text.get(&text) {
                Some(existing) => Arc::clone(existing),
                None => {
                    let text = Arc::new(text);
                    self.text.insert(Arc::clone(&text));
                    text
                }
            });
            if !(table.index_1.is_empty() && table.index_2.is_empty() && table.index_3.is_empty()) {
                let axes = [&mut table.index_1, &mut table.index_2, &mut table.index_3]
                    .map(|axis| self.axis(axis));
                // The axis set holds each allocation alive for the entire
                // interning pass, so identity is a stable grid key.
                let key = axes.each_ref().map(|axis| axis.as_ptr());
                table.shared_grid = Some(Arc::clone(
                    self.grids.entry(key).or_insert_with(|| Arc::new(axes)),
                ));
            }
            self.tables(&mut table.vectors);
        }
    }
}

impl super::Document {
    /// Compact table metadata for binding-owned documents. The public Rust
    /// cell reader continues to return its owned table fields.
    #[doc(hidden)]
    pub fn share_table_storage(
        &mut self,
        progress: Option<&super::ParseProgress>,
    ) -> Result<(), super::ParseError> {
        let mut interner = Interner::default();
        interner.tables(&mut self.driver_waveforms);
        for cell in self
            .cells
            .iter_mut()
            .chain(self.scaled_cells.iter_mut().map(|(_, cell)| cell))
        {
            super::ParseProgress::check_parse(progress)?;
            visit_cell_tables(
                std::slice::from_mut(cell),
                &mut |tables| interner.tables(tables),
                &mut |_| {},
            );
        }
        Ok(())
    }
}
