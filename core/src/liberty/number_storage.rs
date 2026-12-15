//! Bit-exact packed storage for immutable `f64` value lists.
//!
//! Liberty timing and power tables are lists of short decimal literals.
//! Each such value can be stored exactly as an integer multiple of a power
//! of ten: for a scale `s` in `{1, 10, ..., 10^15}`, the integer `n` is
//! accepted only when `n as f64 / s` reproduces the original value bit for
//! bit. Values are packed in independent blocks of at most 256 entries.
//! A decimal block stores a base integer, an optional linear slope (which
//! collapses arithmetic axis progressions to a few bits per entry), the
//! scale, a bit width, and bit-packed unsigned deltas from the prediction.
//! Random access is O(1): one header lookup and one unaligned bit-field
//! extraction per read. A block that no scale represents exactly, or that
//! would not shrink, is stored raw inside the same container, so negative
//! zero, non-finite values, and subnormals keep their exact IEEE bits.
//! [`PackedValues::try_pack`] returns `None` when the packed form is not
//! smaller than the raw `f64` slice; callers then keep a plain slice behind
//! [`FloatValues::Raw`]. Encoding is dependency-free and does bounded work:
//! at most 16 scales per block and one slope candidate. Large blocks use
//! an 8-point sample to discard unsuitable scales.

use std::ops::Range;

/// Maximum number of values per independently encoded block.
const BLOCK: usize = 256;
/// `BLOCK` is a power of two; block index and intra-block index are shifts.
const BLOCK_SHIFT: u32 = 8;
const FLOAT_BYTES: usize = size_of::<f64>();
const WORD_BYTES: usize = size_of::<u64>();
const KIND_RAW: u8 = 0;
const KIND_DECIMAL: u8 = 1;
/// Exact decimal scales, smallest first: the first exact scale also gives
/// the narrowest integers, so the search stops there.
const SCALES: [f64; 16] = [
    1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
];
/// Integers are capped at 2^53 in magnitude so every step (`as f64`, the
/// division by the scale, and the i64 arithmetic) is exact.
const MAX_INTEGER: f64 = (1u64 << 53) as f64;
/// Upper bound on packed words in one block: 255 entries of at most 56 bits
/// (residual ranges stay below 2^56) need fewer than 224 words.
const MAX_WORDS: usize = 256;

/// Per-block metadata. Exactly 24 bytes: raw blocks use only `offset`
/// (index into the raw arena); decimal blocks use every field, with
/// `offset` indexing the shared word arena. The block value count is
/// derived from the total length (every block but the last holds `BLOCK`
/// values), so it is not stored.
#[derive(Clone, Copy, Debug)]
struct BlockHeader {
    /// Decimal: minimum residual. Prediction at `i` is `base + slope * i`.
    base: i64,
    /// Decimal: linear slope per intra-block index; 0 when unused.
    slope: i64,
    /// Raw: first value index in the raw arena. Decimal: first word index
    /// in the word arena.
    offset: u32,
    /// Decimal: bits per delta, 0 for a constant block.
    width: u8,
    /// Decimal: index into [`SCALES`].
    scale_idx: u8,
    /// [`KIND_RAW`] or [`KIND_DECIMAL`].
    kind: u8,
    _pad: u8,
}

/// Packed immutable `f64` values with O(1) random access.
///
/// Produced by [`PackedValues::try_pack`]; see the module documentation for
/// the encoding. Every value round-trips with its exact IEEE bits, including
/// negative zero, non-finite values, and subnormals (those force raw blocks).
#[derive(Debug, Clone)]
pub struct PackedValues {
    len: usize,
    blocks: Box<[BlockHeader]>,
    words: Box<[u64]>,
    raw: Box<[f64]>,
}

/// A borrowed view over a raw slice or a [`PackedValues`].
#[derive(Clone, Copy, Debug)]
pub enum FloatValues<'a> {
    /// Values borrowed unchanged from a plain slice.
    Raw(&'a [f64]),
    /// Values borrowed from their packed form.
    Packed(&'a PackedValues),
    /// A single waveform within a packed stream.
    Window(PackedWindow<'a>),
}

#[derive(Clone, Copy, Debug)]
pub struct PackedWindow<'a> {
    values: &'a PackedValues,
    start: usize,
    len: usize,
}

/// Sequential iterator over [`FloatValues`]; see [`FloatValues::iter`].
pub struct FloatValuesIter<'a> {
    values: FloatValues<'a>,
    index: usize,
}

impl PackedValues {
    /// Packs `values` when the packed form is strictly smaller than the
    /// raw slice (`values.len() * 8` bytes). Returns `None` for inputs too
    /// small to amortize the metadata and whenever packing saves nothing;
    /// the caller keeps the raw slice in that case.
    pub fn try_pack(values: &[f64]) -> Option<Self> {
        let len = values.len();
        if len * FLOAT_BYTES <= size_of::<Self>() + size_of::<BlockHeader>() {
            return None;
        }
        let mut integers = [0i64; BLOCK];
        let mut scratch = [0u64; MAX_WORDS];
        if len <= BLOCK {
            let block = encode_block(values, &mut integers, &mut scratch)?;
            if size_of::<Self>() + size_of::<BlockHeader>() + block.word_count * WORD_BYTES
                >= len * FLOAT_BYTES
            {
                return None;
            }
            return Some(Self {
                len,
                blocks: Box::new([block.header(0)]),
                words: Box::from(&scratch[..block.word_count]),
                raw: Box::default(),
            });
        }
        let mut blocks: Vec<BlockHeader> = Vec::with_capacity(len.div_ceil(BLOCK));
        let mut words: Vec<u64> = Vec::new();
        let mut raw: Vec<f64> = Vec::new();
        for chunk in values.chunks(BLOCK) {
            let encoded = encode_block(chunk, &mut integers, &mut scratch);
            match encoded {
                Some(block) => {
                    let offset = u32::try_from(words.len()).ok()?;
                    words.extend_from_slice(&scratch[..block.word_count]);
                    blocks.push(block.header(offset));
                }
                None => {
                    let offset = u32::try_from(raw.len()).ok()?;
                    raw.extend_from_slice(chunk);
                    blocks.push(BlockHeader {
                        base: 0,
                        slope: 0,
                        offset,
                        width: 0,
                        scale_idx: 0,
                        kind: KIND_RAW,
                        _pad: 0,
                    });
                }
            }
        }
        let packed = Self {
            len,
            blocks: blocks.into_boxed_slice(),
            words: words.into_boxed_slice(),
            raw: raw.into_boxed_slice(),
        };
        (packed.storage_bytes() < len * FLOAT_BYTES).then_some(packed)
    }

    /// Number of packed values.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the packed list is empty. `try_pack` never produces an
    /// empty value, so this is false for every constructed instance.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes occupied by this packed form: the struct itself, one 24-byte
    /// header per block, the packed words, and any raw fallback values.
    /// Compare against `len * 8` for the equivalent raw slice.
    pub fn storage_bytes(&self) -> usize {
        size_of::<Self>()
            + self.blocks.len() * size_of::<BlockHeader>()
            + self.words.len() * WORD_BYTES
            + self.raw.len() * FLOAT_BYTES
    }

    /// Value at `index` with its exact original bits, or `None` when
    /// `index` is out of range.
    #[inline]
    pub fn get(&self, index: usize) -> Option<f64> {
        if index >= self.len {
            return None;
        }
        let header = &self.blocks[index >> BLOCK_SHIFT];
        let intra = index & (BLOCK - 1);
        Some(match header.kind {
            KIND_RAW => self.raw[header.offset as usize + intra],
            _ => decode_decimal(header, &self.words, intra),
        })
    }

    /// Materializes every value with exact bits, in order. Block-decoded
    /// in bulk; prefer [`PackedValues::get`] for random access.
    pub fn to_vec(&self) -> Vec<f64> {
        self.decode_range(0, self.len)
    }

    pub(super) fn window(&self, range: Range<usize>) -> FloatValues<'_> {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        FloatValues::Window(PackedWindow {
            values: self,
            start: range.start,
            len: range.len(),
        })
    }

    fn decode_range(&self, start: usize, len: usize) -> Vec<f64> {
        let mut out: Vec<f64> = Vec::with_capacity(len);
        if len == 0 {
            return out;
        }
        let end = start + len;
        for block_index in start / BLOCK..end.div_ceil(BLOCK) {
            let header = &self.blocks[block_index];
            let origin = block_index * BLOCK;
            let low = start.saturating_sub(origin);
            let high = (end - origin).min(BLOCK);
            match header.kind {
                KIND_RAW => {
                    let offset = header.offset as usize;
                    out.extend_from_slice(&self.raw[offset + low..offset + high]);
                }
                _ => {
                    let scale = SCALES[header.scale_idx as usize];
                    let width = header.width as usize;
                    if width == 0 {
                        for i in low..high {
                            let integer = header.base + header.slope * i as i64;
                            out.push(integer as f64 / scale);
                        }
                        continue;
                    }
                    debug_assert!(width < 64);
                    let mask = (1_u64 << width) - 1;
                    let base_word = header.offset as usize;
                    let mut bit_pos = low * width;
                    for i in low..high {
                        let word = base_word + (bit_pos >> 6);
                        let shift = bit_pos & 63;
                        let mut delta = self.words[word] >> shift;
                        if shift + width > 64 {
                            delta |= self.words[word + 1] << (64 - shift);
                        }
                        delta &= mask;
                        let integer = header.base + header.slope * i as i64 + delta as i64;
                        out.push(integer as f64 / scale);
                        bit_pos += width;
                    }
                }
            }
        }
        out
    }
}

impl<'a> FloatValues<'a> {
    /// Number of values.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Raw(values) => values.len(),
            Self::Packed(values) => values.len(),
            Self::Window(window) => window.len,
        }
    }

    /// Whether the list is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Value at `index` with exact bits (for `Packed`, the decoded value),
    /// or `None` when `index` is out of range.
    #[inline]
    pub fn get(&self, index: usize) -> Option<f64> {
        match self {
            Self::Raw(values) => values.get(index).copied(),
            Self::Packed(values) => values.get(index),
            Self::Window(window) => {
                if index < window.len {
                    window.values.get(window.start + index)
                } else {
                    None
                }
            }
        }
    }

    /// Sequential iterator over the values in order.
    pub fn iter(&self) -> FloatValuesIter<'a> {
        FloatValuesIter {
            values: *self,
            index: 0,
        }
    }

    /// Materializes every value with exact bits, in order.
    pub fn to_vec(&self) -> Vec<f64> {
        match self {
            Self::Raw(values) => values.to_vec(),
            Self::Packed(values) => values.to_vec(),
            Self::Window(window) => window.values.decode_range(window.start, window.len),
        }
    }
}

impl Iterator for FloatValuesIter<'_> {
    type Item = f64;

    #[inline]
    fn next(&mut self) -> Option<f64> {
        let value = self.values.get(self.index)?;
        self.index += 1;
        Some(value)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.values.len() - self.index;
        (remaining, Some(remaining))
    }

    #[inline]
    fn count(self) -> usize {
        self.values.len() - self.index
    }
}

impl ExactSizeIterator for FloatValuesIter<'_> {}

impl std::iter::FusedIterator for FloatValuesIter<'_> {}

struct EncodedBlock {
    base: i64,
    slope: i64,
    scale_idx: u8,
    width: u8,
    word_count: usize,
}

impl EncodedBlock {
    fn header(&self, offset: u32) -> BlockHeader {
        BlockHeader {
            base: self.base,
            slope: self.slope,
            offset,
            width: self.width,
            scale_idx: self.scale_idx,
            kind: KIND_DECIMAL,
            _pad: 0,
        }
    }
}

/// The unique integer `n` with `n as f64 / scale` bit-equal to `value`, or
/// `None`. The bit comparison is the correctness guard: it rejects negative
/// zero (`0 / scale` is positive zero), non-finite and subnormal values,
/// and any value that is not the correctly rounded quotient of an integer
/// within 2^53 at this scale.
#[inline]
fn exact_integer(value: f64, scale: f64) -> Option<i64> {
    let integer = (value * scale).round();
    if !integer.is_finite() || integer.abs() > MAX_INTEGER {
        return None;
    }
    let encoded = integer as i64;
    ((encoded as f64 / scale).to_bits() == value.to_bits()).then_some(encoded)
}

/// Bits needed for the unsigned range `min..=max`; 0 when `min == max`.
/// Callers keep both bounds within 2^53, so `max - min` cannot overflow.
#[inline]
fn bit_width(min: i64, max: i64) -> u32 {
    u64::BITS - ((max - min) as u64).leading_zeros()
}

fn words_needed(width: u32, count: usize) -> usize {
    (width as usize * count).div_ceil(64)
}

/// Encodes one block at the smallest exact scale. Returns `None` when no
/// scale represents every value exactly, or when the packed words would
/// not be smaller than the raw block bytes (larger scales only widen the
/// integers, so the first exact scale decides). On `Some`, `scratch` holds
/// the first `word_count` packed words. Large blocks sample eight positions
/// per scale to limit encoding work. A successful scale takes one full
/// conversion pass and evaluates one slope candidate.
fn encode_block(
    chunk: &[f64],
    integers: &mut [i64; BLOCK],
    scratch: &mut [u64; MAX_WORDS],
) -> Option<EncodedBlock> {
    let count = chunk.len();
    debug_assert!((1..=BLOCK).contains(&count));
    for (scale_idx, &scale) in SCALES.iter().enumerate() {
        let step = count.div_ceil(8).max(1);
        if count >= 128
            && chunk
                .iter()
                .step_by(step)
                .any(|&value| exact_integer(value, scale).is_none())
        {
            continue;
        }
        let mut min = i64::MAX;
        let mut max = i64::MIN;
        let mut valid = true;
        for (slot, &value) in integers.iter_mut().zip(chunk) {
            match exact_integer(value, scale) {
                Some(integer) => {
                    *slot = integer;
                    min = min.min(integer);
                    max = max.max(integer);
                }
                None => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid {
            continue;
        }
        let integers = &integers[..count];
        let mut base = min;
        let mut slope: i64 = 0;
        let mut width = bit_width(min, max);
        if count >= 2 {
            let candidate = (integers[count - 1] - integers[0]) / (count as i64 - 1);
            if candidate != 0 {
                let mut residual_min = i64::MAX;
                let mut residual_max = i64::MIN;
                for (index, &integer) in integers.iter().enumerate() {
                    let residual = integer - candidate * index as i64;
                    residual_min = residual_min.min(residual);
                    residual_max = residual_max.max(residual);
                }
                let residual_width = bit_width(residual_min, residual_max);
                if words_needed(residual_width, count) < words_needed(width, count) {
                    base = residual_min;
                    slope = candidate;
                    width = residual_width;
                }
            }
        }
        let word_count = words_needed(width, count);
        debug_assert!(word_count <= MAX_WORDS);
        if word_count * WORD_BYTES >= count * FLOAT_BYTES {
            return None;
        }
        scratch[..word_count].fill(0);
        if width != 0 {
            let width = width as usize;
            for (index, &integer) in integers.iter().enumerate() {
                let offset = index * width;
                let word = offset >> 6;
                let shift = offset & 63;
                let delta = (integer - slope * index as i64 - base) as u64;
                scratch[word] |= delta << shift;
                if shift + width > 64 {
                    scratch[word + 1] |= delta >> (64 - shift);
                }
            }
        }
        return Some(EncodedBlock {
            base,
            slope,
            scale_idx: u8::try_from(scale_idx).expect("16 scales fit in u8"),
            width: u8::try_from(width).expect("widths fit in u8"),
            word_count,
        });
    }
    None
}

/// Decodes one decimal-block value at intra-block `intra`.
#[inline]
fn decode_decimal(header: &BlockHeader, words: &[u64], intra: usize) -> f64 {
    let scale = SCALES[header.scale_idx as usize];
    let prediction = header.base + header.slope * intra as i64;
    let width = header.width as usize;
    if width == 0 {
        return prediction as f64 / scale;
    }
    debug_assert!(width < 64);
    let offset = intra * width;
    let word = header.offset as usize + (offset >> 6);
    let shift = offset & 63;
    let mut delta = words[word] >> shift;
    if shift + width > 64 {
        delta |= words[word + 1] << (64 - shift);
    }
    delta &= (1_u64 << width) - 1;
    (prediction + delta as i64) as f64 / scale
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(values: &[f64]) -> Vec<u64> {
        values.iter().map(|value| value.to_bits()).collect()
    }

    fn assert_roundtrip(packed: &PackedValues, expected: &[f64]) {
        assert_eq!(packed.len(), expected.len());
        assert!(!packed.is_empty());
        for (index, &value) in expected.iter().enumerate() {
            assert_eq!(
                packed.get(index).map(|v| v.to_bits()),
                Some(value.to_bits()),
                "index {index}"
            );
        }
        assert_eq!(packed.get(expected.len()), None);
        assert_eq!(bits(&packed.to_vec()), bits(expected));
        let view = FloatValues::Packed(packed);
        assert_eq!(view.len(), expected.len());
        assert!(!view.is_empty());
        assert_eq!(bits(&view.to_vec()), bits(expected));
        let iterated: Vec<u64> = view.iter().map(|v| v.to_bits()).collect();
        assert_eq!(iterated, bits(expected));
        assert_eq!(view.iter().len(), expected.len());
        assert_eq!(view.iter().count(), expected.len());
    }

    #[test]
    fn decimal_tables_roundtrip_and_shrink() {
        // Monotonic axis values and decimal delays built as integer / scale
        // quotients, so an exact scale exists by construction.
        let mut values: Vec<f64> = (0..1000).map(|i| i as f64 / 1000.0).collect();
        values.extend((0..1000).map(|i| ((i * 37) % 100_003) as f64 / 10_000.0));
        values.extend((0..300).map(|_| 0.1234));
        let packed = PackedValues::try_pack(&values).expect("decimals pack");
        assert!(
            packed.storage_bytes() < values.len() * FLOAT_BYTES,
            "packed {} bytes for {} values",
            packed.storage_bytes(),
            values.len()
        );
        assert_roundtrip(&packed, &values);
    }

    #[test]
    fn specials_force_raw_blocks_but_keep_bits() {
        let specials: Vec<f64> = (0..BLOCK)
            .map(|index| match index % 7 {
                0 => -0.0,
                1 => f64::from_bits(0x7ff8_0000_0000_0123),
                2 => f64::INFINITY,
                3 => f64::MIN_POSITIVE / 2.0,
                4 => f64::NEG_INFINITY,
                5 => f64::MAX,
                _ => 0.0,
            })
            .collect();
        let decimals: Vec<f64> = (0..BLOCK).map(|i| (i as f64 - 125.0) / 100_000.0).collect();
        let mut values = specials.clone();
        values.extend(decimals);
        let packed = PackedValues::try_pack(&values).expect("mixed data packs");
        assert!(packed.storage_bytes() < values.len() * FLOAT_BYTES);
        assert_roundtrip(&packed, &values);
        assert_eq!(
            packed.get(0).map(|v| v.to_bits()),
            Some((-0.0f64).to_bits())
        );
    }

    #[test]
    fn raw_fallback_when_packing_cannot_save() {
        assert!(PackedValues::try_pack(&[]).is_none());
        assert!(PackedValues::try_pack(&[1.0]).is_none());
        assert!(PackedValues::try_pack(&[0.25, 0.5, 0.75]).is_none());
        // All negative zero: no exact scale (0 / scale is positive zero),
        // so every block is raw and the container cannot save bytes.
        assert!(PackedValues::try_pack(&[-0.0; BLOCK]).is_none());
        // Incompressible pseudo-random bit patterns.
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let random: Vec<f64> = (0..1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                f64::from_bits(state)
            })
            .collect();
        assert!(PackedValues::try_pack(&random).is_none());
    }

    #[test]
    fn float_values_raw_view() {
        let values = [0.0, -0.0, f64::NAN, 1.5];
        let view = FloatValues::Raw(&values);
        assert_eq!(view.len(), 4);
        assert!(!view.is_empty());
        assert_eq!(view.get(1).map(|v| v.to_bits()), Some((-0.0f64).to_bits()));
        assert_eq!(view.get(4), None);
        assert_eq!(bits(&view.to_vec()), bits(&values));
        let empty: [f64; 0] = [];
        let empty_view = FloatValues::Raw(&empty);
        assert_eq!(empty_view.len(), 0);
        assert!(empty_view.is_empty());
        assert_eq!(empty_view.get(0), None);
        assert_eq!(empty_view.iter().count(), 0);
    }

    #[test]
    #[ignore = "performance probe: run with --ignored --nocapture"]
    fn perf_pack_and_access() {
        use std::hint::black_box;
        use std::time::Instant;

        // Liberty-like mix: monotonic axes, pseudo-random decimal delays,
        // constants, and a raw specials block every 64 blocks.
        let block_count = 1024usize;
        let mut values: Vec<f64> = Vec::with_capacity(block_count * BLOCK);
        for block in 0..block_count {
            for i in 0..BLOCK {
                let index = block * BLOCK + i;
                values.push(match block % 64 {
                    0 => match i % 7 {
                        0 => -0.0,
                        1 => f64::from_bits(0x7ff8_0000_0000_0123),
                        2 => f64::INFINITY,
                        3 => f64::MIN_POSITIVE / 2.0,
                        4 => f64::NEG_INFINITY,
                        5 => f64::MAX,
                        _ => 0.0,
                    },
                    1..=31 => ((block % 8) * 1000 + i) as f64 / 1000.0,
                    32..=62 => {
                        let mixed = (index.wrapping_mul(2654435761) >> 16) % 1_000_000;
                        mixed as f64 / 10_000.0
                    }
                    _ => 0.001234,
                });
            }
        }
        let start = Instant::now();
        let packed = PackedValues::try_pack(black_box(&values)).expect("mixed data packs");
        let pack_elapsed = start.elapsed();
        let raw_bytes = values.len() * FLOAT_BYTES;
        let packed_bytes = packed.storage_bytes();
        assert!(packed_bytes < raw_bytes * 3 / 4);
        assert_roundtrip(&packed, &values);
        for range in [0..0, 0..1, BLOCK - 3..BLOCK + 4, BLOCK..BLOCK * 2] {
            let window = packed.window(range.clone());
            assert_eq!(bits(&window.to_vec()), bits(&values[range]));
            assert_eq!(window.get(window.len()), None);
        }

        let start = Instant::now();
        let materialized = packed.to_vec();
        let to_vec_elapsed = start.elapsed();
        assert_eq!(bits(&materialized), bits(&values));

        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut checksum = 0u64;
        let start = Instant::now();
        for _ in 0..1_000_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let index = (state >> 11) as usize % values.len();
            checksum ^= packed.get(index).expect("in range").to_bits();
        }
        let random_get_elapsed = start.elapsed();
        assert_ne!(black_box(checksum), 0);
        let start = Instant::now();
        let iterated_checksum = FloatValues::Packed(&packed)
            .iter()
            .fold(0u64, |acc, value| acc ^ value.to_bits());
        let iter_elapsed = start.elapsed();
        assert_ne!(black_box(iterated_checksum), 0);
        println!(
            "values={} raw_bytes={} packed_bytes={} ratio={:.3} \
             pack={:?} ({:.1} ns/value) to_vec={:?} ({:.1} ns/value) \
             random_get={:?} ({:.1} ns/get) iter={:?} ({:.1} ns/value)",
            values.len(),
            raw_bytes,
            packed_bytes,
            packed_bytes as f64 / raw_bytes as f64,
            pack_elapsed,
            pack_elapsed.as_nanos() as f64 / values.len() as f64,
            to_vec_elapsed,
            to_vec_elapsed.as_nanos() as f64 / values.len() as f64,
            random_get_elapsed,
            random_get_elapsed.as_nanos() as f64 / 1_000_000.0,
            iter_elapsed,
            iter_elapsed.as_nanos() as f64 / values.len() as f64,
        );
    }
}
