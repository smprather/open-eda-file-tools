//! Share immutable grids and metadata within one parsed library.

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use hashbrown::{Equivalent, HashSet};

use crate::def::{FastHashMap, FxBuildHasher};

use super::{
    CcsVectorSet, CellData, FrozenWaves, PackedValues, ParseError, ParseProgress, TableEncoding,
    TimingTableData, visit_cell_tables,
};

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

    fn grid(&mut self, axes: Grid) -> Arc<Grid> {
        // The axis set holds each allocation alive for the entire interning
        // pass, so allocation identity is a stable grid key.
        let key = axes.each_ref().map(|axis| axis.as_ptr());
        Arc::clone(self.grids.entry(key).or_insert_with(|| Arc::new(axes)))
    }

    pub(super) fn share_grid(&mut self, axes: Grid) -> Arc<Grid> {
        let axes = axes.map(|axis| self.share_numbers(axis));
        self.grid(axes)
    }

    pub(super) fn share_numbers(&mut self, numbers: Arc<[f64]>) -> Arc<[f64]> {
        if numbers.is_empty() {
            Arc::clone(&self.empty)
        } else if let Some(existing) = self.axes.get(&AxisView(&numbers)) {
            Arc::clone(&existing.0)
        } else {
            self.axes.insert(AxisKey(Arc::clone(&numbers)));
            numbers
        }
    }

    fn waves(&mut self, waves: &mut CcsVectorSet) {
        if let Some(waves) = waves.frozen.as_mut().and_then(Arc::get_mut) {
            waves.share(self);
        }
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
                table.shared_grid = Some(self.grid(axes));
            }
            self.waves(&mut table.compact_vectors);
            self.tables(&mut table.vectors);
        }
    }
}

fn pack_tables(tables: &mut [TimingTableData]) {
    for table in tables {
        if let Some(values) = PackedValues::try_pack(&table.values) {
            if values.storage_bytes() + size_of::<u64>() < table.values.len() * size_of::<f64>() {
                table.values = Vec::new();
                table.encoding = Some(Box::new(TableEncoding::Samples(values)));
            }
        }
        FrozenWaves::freeze(&mut table.compact_vectors);
        pack_tables(&mut table.vectors);
    }
}

pub(super) fn pack_cell(
    cell: &mut CellData,
    progress: Option<&ParseProgress>,
) -> Result<(), ParseError> {
    ParseProgress::check_parse(progress)?;
    visit_cell_tables(
        std::slice::from_mut(cell),
        &mut pack_tables,
        &mut FrozenWaves::freeze,
    );
    Ok(())
}

fn share_cell(cell: &mut CellData, interner: &RefCell<Interner>) {
    visit_cell_tables(
        std::slice::from_mut(cell),
        &mut |tables| interner.borrow_mut().tables(tables),
        &mut |waves| interner.borrow_mut().waves(waves),
    );
}

pub(super) fn compact_cell(cell: &mut CellData) {
    // With no progress callback, this pass cannot be canceled.
    pack_cell(cell, None).unwrap();
    share_cell(cell, &RefCell::new(Interner::default()));
}

impl super::Document {
    /// Intern grids and metadata after worker results and late header groups
    /// have been assembled. The driver tables are small and pack here too.
    pub(super) fn share_table_storage(
        &mut self,
        progress: Option<&ParseProgress>,
    ) -> Result<(), ParseError> {
        pack_tables(&mut self.driver_waveforms);
        let interner = RefCell::new(Interner::default());
        interner.borrow_mut().tables(&mut self.driver_waveforms);
        for cell in self
            .cells
            .iter_mut()
            .chain(self.scaled_cells.iter_mut().map(|(_, cell)| cell))
        {
            ParseProgress::check_parse(progress)?;
            share_cell(cell, &interner);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_with(values: Vec<f64>) -> TimingTableData {
        TimingTableData {
            name: String::new(),
            sigma_type: None,
            index_1: Vec::new(),
            index_2: Vec::new(),
            index_3: Vec::new(),
            values,
            template: None,
            axis_vars: [None, None, None],
            reference_time: None,
            vectors: Vec::new(),
            compact_vectors: CcsVectorSet::default(),
            local_axes: [false; 3],
            shared_text: None,
            shared_grid: None,
            encoding: None,
        }
    }

    fn bits(values: &[f64]) -> Vec<u64> {
        values.iter().map(|v| v.to_bits()).collect()
    }

    fn assert_roundtrip(table: &TimingTableData, expected: &[f64]) {
        assert_eq!(bits(&table.table_values().to_vec()), bits(expected));
    }

    #[test]
    fn packs_49_value_table() {
        let expected: Vec<f64> = (0..49).map(|i| i as f64 / 1000.0).collect();
        let mut tables = vec![table_with(expected.clone())];
        pack_tables(&mut tables);
        assert!(
            matches!(
                tables[0].encoding.as_deref(),
                Some(TableEncoding::Samples(_))
            ),
            "49-value decimal table must pack"
        );
        assert_roundtrip(&tables[0], &expected);
    }

    #[test]
    fn tiny_and_incompressible_tables_stay_raw() {
        let tiny = vec![0.25, 0.5, 0.75];
        let mut tables = vec![table_with(tiny.clone())];
        pack_tables(&mut tables);
        assert!(tables[0].encoding.is_none());
        assert_roundtrip(&tables[0], &tiny);

        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let random: Vec<f64> = (0..49)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                f64::from_bits(state)
            })
            .collect();
        let mut tables = vec![table_with(random.clone())];
        pack_tables(&mut tables);
        assert!(tables[0].encoding.is_none());
        assert_roundtrip(&tables[0], &random);
    }

    #[test]
    fn packed_table_roundtrips_specials() {
        let mut expected: Vec<f64> = (0..400).map(|i| i as f64 / 10_000.0).collect();
        expected[0] = -0.0;
        expected[1] = f64::from_bits(0x7ff8_0000_0000_0123);
        expected[2] = f64::INFINITY;
        expected[3] = f64::MIN_POSITIVE / 2.0;
        expected[4] = f64::NEG_INFINITY;
        let mut tables = vec![table_with(expected.clone())];
        pack_tables(&mut tables);
        assert!(
            matches!(
                tables[0].encoding.as_deref(),
                Some(TableEncoding::Samples(_))
            ),
            "400-value table with one poisoned block must pack"
        );
        assert_roundtrip(&tables[0], &expected);
        // Cloned tables keep exact bits through the packed encoding.
        let cloned = tables[0].clone();
        assert_roundtrip(&cloned, &expected);
    }
}
