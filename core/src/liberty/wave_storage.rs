//! Separate the CCS coordinate grid, time samples, and amplitude samples.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use super::dense_ccs::DenseCcs;
use super::number_storage::{FloatValues, PackedValues};
use super::table_storage::{Grid, Interner};
use super::{CcsTemplate, CcsVectorEntry, CcsVectorSet, missing_ccs_axes};

#[derive(Debug, Clone)]
enum Stream {
    Raw(Box<[f64]>),
    Packed(Box<PackedValues>),
    Repeated(Arc<[f64]>),
}

impl Stream {
    fn new(raw: Vec<f64>, packed: Option<PackedValues>) -> Self {
        match packed {
            Some(packed) => Self::Packed(Box::new(packed)),
            None => Self::Raw(raw.into_boxed_slice()),
        }
    }

    fn window(&self, range: Range<usize>) -> FloatValues<'_> {
        match self {
            Self::Raw(values) => FloatValues::Raw(&values[range]),
            Self::Packed(values) => values.window(range),
            Self::Repeated(values) => FloatValues::Raw(values),
        }
    }
}

#[derive(Debug, Clone)]
enum Layout {
    Dense {
        grid: Arc<Grid>,
        reference_times: Option<Box<[f64]>>,
        flags: u16,
    },
    Explicit {
        axes: Box<[f64]>,
        entries: Box<[CcsVectorEntry]>,
    },
}

#[derive(Debug, Clone)]
pub(super) struct FrozenWaves {
    layout: Layout,
    // The end of one wave is the start of the next. The final pair is a
    // sentinel so that short and irregular waves need no separate lengths.
    offsets: Box<[[u32; 2]]>,
    times: Stream,
    values: Stream,
    templates: Vec<CcsTemplate>,
}

impl FrozenWaves {
    pub(super) fn freeze(set: &mut CcsVectorSet) {
        if set.frozen.is_some() || set.entries.is_empty() || set.pool.len() > u32::MAX as usize {
            return;
        }

        if set.entries.len() < 3 && set.pool.len() < 64 {
            return;
        }
        let dense = DenseCcs::recognize(&set.pool, &set.entries);
        let (time_len, value_len) = set.entries.iter().fold((0, 0), |(time, value), entry| {
            (
                time + entry.index_3_len as usize,
                value + entry.values_len as usize,
            )
        });
        let raw_bytes = (time_len + value_len) * size_of::<f64>();
        let extra_bytes = (set.entries.len() + 1) * size_of::<[u32; 2]>() + size_of::<Self>();
        if dense.is_none() && raw_bytes <= extra_bytes {
            return;
        }
        let mut times = Vec::with_capacity(time_len);
        let mut values = Vec::with_capacity(value_len);
        let mut offsets = Vec::with_capacity(set.entries.len() + 1);
        for entry in &set.entries {
            let time_start =
                entry.data_start as usize + entry.index_1_len as usize + entry.index_2_len as usize;
            let value_start = time_start + entry.index_3_len as usize;
            offsets.push([times.len() as u32, values.len() as u32]);
            times.extend_from_slice(&set.pool[time_start..value_start]);
            values
                .extend_from_slice(&set.pool[value_start..value_start + entry.values_len as usize]);
        }
        offsets.push([times.len() as u32, values.len() as u32]);

        let packed_times = PackedValues::try_pack(&times);
        // A short voltage waveform often uses the same voltage levels for
        // every slew. Keep a single copy, later shared across wave sets.
        let repeated = if value_len <= 64 && set.entries.len() > 1 {
            let width = set.entries[0].values_len as usize;
            width > 0
                && set
                    .entries
                    .iter()
                    .all(|entry| entry.values_len as usize == width)
                && values.chunks_exact(width).skip(1).all(|wave| {
                    wave.iter()
                        .zip(&values[..width])
                        .all(|(a, b)| a.to_bits() == b.to_bits())
                })
        } else {
            false
        };
        let packed_values = if repeated {
            None
        } else {
            PackedValues::try_pack(&values)
        };
        let layout = if let Some(dense) = dense {
            Layout::Dense {
                grid: Arc::new([dense.slews.into(), dense.loads.into(), Arc::default()]),
                reference_times: dense.reference_times.map(Vec::into_boxed_slice),
                flags: set.entries[0].flags_and_template,
            }
        } else {
            let coordinate_len = set.pool.len() - time_len - value_len;
            let amplitudes = if repeated {
                set.entries[0].values_len as usize
            } else {
                value_len
            };
            let packed_bytes = packed_times
                .as_ref()
                .map_or(time_len * size_of::<f64>(), PackedValues::storage_bytes)
                + packed_values
                    .as_ref()
                    .map_or(amplitudes * size_of::<f64>(), PackedValues::storage_bytes);
            if raw_bytes - packed_bytes <= extra_bytes {
                return;
            }
            let mut axes = Vec::with_capacity(coordinate_len);
            let mut entries = std::mem::take(&mut set.entries);
            for entry in &mut entries {
                let start = entry.data_start as usize;
                let end = start + entry.index_1_len as usize + entry.index_2_len as usize;
                entry.data_start = axes.len() as u32;
                axes.extend_from_slice(&set.pool[start..end]);
            }
            Layout::Explicit {
                axes: axes.into_boxed_slice(),
                entries: entries.into_boxed_slice(),
            }
        };
        let values = if repeated {
            Stream::Repeated(Arc::from(&values[..(offsets[1][1] as usize)]))
        } else {
            Stream::new(values, packed_values)
        };
        set.frozen = Some(Arc::new(Self {
            layout,
            offsets: offsets.into_boxed_slice(),
            times: Stream::new(times, packed_times),
            values,
            templates: std::mem::take(&mut set.templates),
        }));
        set.pool = Vec::new();
        set.entries = Vec::new();
    }

    pub(super) fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub(super) fn templates_for_resolution(&mut self) -> (&mut [CcsTemplate], u16) {
        let missing = match &self.layout {
            Layout::Dense { flags, .. } => !flags & 0x7,
            Layout::Explicit { entries, .. } => missing_ccs_axes(entries),
        };
        (&mut self.templates, missing)
    }

    pub(super) fn share(&mut self, interner: &mut Interner) {
        if let Layout::Dense { grid, .. } = &mut self.layout {
            *grid = interner.share_grid(grid.each_ref().map(Arc::clone));
        }
        if let Stream::Repeated(values) = &mut self.values {
            *values = interner.share_numbers(Arc::clone(values));
        }
    }

    fn flags(&self, i: usize) -> u16 {
        match &self.layout {
            Layout::Dense { flags, .. } => *flags,
            Layout::Explicit { entries, .. } => entries[i].flags_and_template,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct WaveView {
    waves: Arc<FrozenWaves>,
    index: usize,
    // Python can enumerate waves and read samples without decoding a time
    // axis. Calls that need a contiguous time axis cache just this wave.
    time: OnceLock<Box<[f64]>>,
}

impl WaveView {
    pub(super) fn new(waves: &Arc<FrozenWaves>, index: usize) -> Self {
        assert!(index < waves.len());
        Self {
            waves: Arc::clone(waves),
            index,
            time: OnceLock::new(),
        }
    }

    fn flags(&self) -> u16 {
        self.waves.flags(self.index)
    }

    pub(super) fn reference_time(&self) -> Option<f64> {
        if self.flags() & 0x8 == 0 {
            return None;
        }
        match &self.waves.layout {
            Layout::Dense {
                grid,
                reference_times,
                ..
            } => Some(reference_times.as_ref().unwrap()[self.index / grid[1].len()]),
            Layout::Explicit { entries, .. } => Some(entries[self.index].reference_time),
        }
    }

    pub(super) fn template(&self) -> Option<&CcsTemplate> {
        let slot = (self.flags() >> 4) as usize;
        slot.checked_sub(1)
            .map(|index| &self.waves.templates[index])
    }

    pub(super) fn local_axes(&self) -> [bool; 3] {
        let flags = self.flags();
        [0, 1, 2].map(|axis| flags & (1 << axis) != 0)
    }

    fn range(&self, stream: usize) -> Range<usize> {
        self.waves.offsets[self.index][stream] as usize
            ..self.waves.offsets[self.index + 1][stream] as usize
    }

    fn inherited_axis(&self, axis: usize) -> &[f64] {
        self.template().map_or(&[], |template| &template.2[axis])
    }

    fn local_coordinate(&self, axis: usize) -> &[f64] {
        match &self.waves.layout {
            Layout::Dense { grid, .. } => {
                let width = grid[1].len();
                let position = if axis == 0 {
                    self.index / width
                } else {
                    self.index % width
                };
                std::slice::from_ref(&grid[axis][position])
            }
            Layout::Explicit { axes, entries } => {
                let entry = &entries[self.index];
                let start = entry.data_start as usize;
                let mid = start + entry.index_1_len as usize;
                if axis == 0 {
                    &axes[start..mid]
                } else {
                    &axes[mid..mid + entry.index_2_len as usize]
                }
            }
        }
    }

    pub(super) fn axis_lengths(&self) -> [usize; 3] {
        [0, 1, 2].map(|axis| {
            if self.flags() & (1 << axis) == 0 {
                self.inherited_axis(axis).len()
            } else if axis == 2 {
                self.range(0).len()
            } else {
                self.local_coordinate(axis).len()
            }
        })
    }

    pub(super) fn axis(&self, axis: usize) -> &[f64] {
        if self.flags() & (1 << axis) == 0 {
            return self.inherited_axis(axis);
        }
        if axis < 2 {
            return self.local_coordinate(axis);
        }
        match self.waves.times.window(self.range(0)) {
            FloatValues::Raw(times) => times,
            times => self.time.get_or_init(|| times.to_vec().into_boxed_slice()),
        }
    }

    pub(super) fn values(&self) -> FloatValues<'_> {
        self.waves.values.window(self.range(1))
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::time::Instant;

    use super::*;

    fn rectangle(slews: u16, loads: u16, samples: u16) -> CcsVectorSet {
        let mut set = CcsVectorSet::default();
        let slot = set.intern_template("ccs").unwrap();
        set.templates[0].1[2] = Some("time".to_owned());
        set.templates[0].2[2] = vec![0.125, 0.25, 0.375];
        for slew in 0..slews {
            for load in 0..loads {
                set.entries.push(CcsVectorEntry {
                    reference_time: slew as f64 / 1000.0,
                    data_start: set.pool.len() as u32,
                    values_len: u32::from(samples),
                    index_1_len: 1,
                    index_2_len: 1,
                    index_3_len: samples,
                    flags_and_template: (slot << 4) | 0xf,
                });
                set.pool.extend([slew as f64 / 10.0, load as f64 / 100.0]);
                set.pool
                    .extend((0..samples).map(|sample| (slew + sample) as f64 / 1000.0));
                set.pool
                    .extend((0..samples).map(|sample| (load + sample) as f64 / 10_000.0));
            }
        }
        set
    }

    #[test]
    #[ignore = "local release-mode benchmark for CCS packing and waveform access"]
    fn wave_storage_performance() {
        let dense = rectangle(7, 7, 23);
        let mut explicit = dense.clone();
        explicit.entries.swap(1, 4);
        // Inherit the time axis of one irregular wave. Its pool still
        // contains values only after the two coordinates.
        let first = &mut explicit.entries[0];
        first.values_len += u32::from(first.index_3_len);
        first.index_3_len = 0;
        first.flags_and_template &= !0x4;

        for (label, raw) in [
            ("dense", dense),
            ("explicit", explicit),
            ("repeated", rectangle(3, 1, 5)),
        ] {
            let mut sets = vec![raw.clone(); 512];
            let started = Instant::now();
            for set in &mut sets {
                FrozenWaves::freeze(black_box(set));
            }
            let packed = started.elapsed();
            let mut interner = Interner::default();
            let mut first_grid = None;
            let mut first_samples = None;
            for set in &mut sets {
                let waves = Arc::get_mut(set.frozen.as_mut().unwrap()).unwrap();
                waves.share(&mut interner);
                if let Layout::Dense { grid, .. } = &waves.layout {
                    assert!(Arc::ptr_eq(
                        first_grid.get_or_insert_with(|| Arc::clone(grid)),
                        grid
                    ));
                }
                if label == "repeated" {
                    let Stream::Repeated(samples) = &waves.values else {
                        panic!("repeated amplitudes should be shared");
                    };
                    assert!(Arc::ptr_eq(
                        first_samples.get_or_insert_with(|| Arc::clone(samples)),
                        samples
                    ));
                }
            }
            let frozen = &sets[0];
            for (index, old) in raw.materialize_all().into_iter().enumerate() {
                let new = frozen.view_one(index);
                assert_eq!(new.table_name(), old.name);
                assert_eq!(new.table_template(), old.template.as_deref());
                assert_eq!(new.table_axis_vars(), &old.axis_vars);
                assert_eq!(
                    new.reference_time.map(f64::to_bits),
                    old.reference_time.map(f64::to_bits)
                );
                for (axis, original) in
                    new.table_axes()
                        .into_iter()
                        .zip([old.index_1, old.index_2, old.index_3])
                {
                    assert!(
                        axis.iter()
                            .map(|v| v.to_bits())
                            .eq(original.into_iter().map(f64::to_bits))
                    );
                }
                assert!(
                    new.table_values()
                        .iter()
                        .map(f64::to_bits)
                        .eq(old.values.into_iter().map(f64::to_bits))
                );
            }
            let views: Vec<_> = sets
                .iter()
                .flat_map(|set| (0..set.len()).map(|i| set.view_one(i)))
                .collect();
            let started = Instant::now();
            let mut sum = 0.0;
            let sample_count = views[0].table_values().len();
            for i in 0..500_000 {
                sum += views[i % views.len()]
                    .table_values()
                    .get(black_box(i % sample_count.min(23)))
                    .unwrap();
            }
            black_box(sum);
            println!(
                "{label}: {} groups packed in {packed:?}, {:.1} ns/value",
                sets.len(),
                started.elapsed().as_nanos() as f64 / 500_000.0
            );
        }
    }
}
