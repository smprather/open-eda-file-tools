use super::*;
use flate2::{Compression, write::GzEncoder};
use std::fs;
use std::io::BufWriter;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(directory: &Path) -> (std::path::PathBuf, std::path::PathBuf, CellFilter) {
    let plain = directory.join("perf.lib");
    let gzip = directory.join("perf.lib.gz");
    let mut writer = BufWriter::new(File::create(&plain).unwrap());
    writeln!(writer, "library (perf) {{").unwrap();
    let mut state = 91u64;
    // Variable table data sustains both scanning and inflation work. Keep
    // only ten cells so building the result cannot hide reader overhead.
    for i in 0..16_000 {
        let name = if i < 10 { "BUF" } else { "OTHER" };
        writeln!(
            writer,
            "cell ({name}{i}) {{ area : 1; pin(Y) {{ timing() {{ cell_rise (t) {{ values("
        )
        .unwrap();
        for row in 0..18 {
            write!(writer, "\"").unwrap();
            for column in 0..64 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                write!(
                    writer,
                    "0.{:06}{}",
                    (state >> 32) % 1_000_000,
                    if column == 63 { "" } else { ", " }
                )
                .unwrap();
            }
            writeln!(writer, "\"{}", if row == 17 { "" } else { "," }).unwrap();
        }
        writeln!(writer, "); }} }} }} }}").unwrap();
    }
    writeln!(writer, "}}").unwrap();
    writer.flush().unwrap();
    let mut encoder = GzEncoder::new(File::create(&gzip).unwrap(), Compression::fast());
    io::copy(&mut File::open(&plain).unwrap(), &mut encoder).unwrap();
    encoder.finish().unwrap();
    (plain, gzip, CellFilter::regex(r"^BUF[0-9]+$").unwrap())
}

#[test]
#[ignore = "release-mode performance test; run it explicitly on Liberty parser changes"]
fn selective_digest_performance() {
    let _limit_lock = crate::threads::TEST_LIMIT_LOCK.lock().unwrap();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = Scratch(std::env::temp_dir().join(format!("open-eda-liberty-{timestamp}")));
    fs::create_dir(&directory.0).unwrap();
    let (plain, gzip, filter) = fixture(&directory.0);
    let threads = crate::threads::budget();
    assert!(
        threads > 1,
        "the parallel reader benchmark needs two or more CPUs"
    );

    for path in [plain, gzip] {
        let label = path.file_name().unwrap().to_str().unwrap();
        let expected = crate::input::format_digest(
            blake3::Hasher::new()
                .update_reader(File::open(&path).unwrap())
                .unwrap()
                .finalize(),
        );
        let measure = |digest: bool| {
            let start = Instant::now();
            let document = parse_file_document_inner(
                path.to_str().unwrap(),
                Some(&filter),
                false,
                None,
                digest,
            )
            .unwrap();
            let elapsed = start.elapsed();
            assert_eq!(document.cells.len(), 10);
            assert_eq!(
                document.digest.as_deref(),
                digest.then_some(expected.as_str())
            );
            elapsed
        };
        let _ = measure(false);
        let _ = measure(true);
        let mut base = Vec::new();
        let mut hashed = Vec::new();
        for i in 0..7 {
            let (before, after) = if i % 2 == 0 {
                (measure(false), measure(true))
            } else {
                let after = measure(true);
                (measure(false), after)
            };
            base.push(before);
            hashed.push(after);
        }
        let median = |times: &mut [Duration]| {
            times.sort_unstable();
            times[times.len() / 2].as_secs_f64()
        };
        let baseline = median(&mut base);
        let with_digest = median(&mut hashed);
        let overhead = with_digest / baseline;
        println!(
            "{label} ({threads} threads): {baseline:.3} s without digest, {with_digest:.3} s with digest ({:+.1}%)",
            (overhead - 1.0) * 100.0
        );
        // Hosted runners have fewer CPUs and noisier timings than the 500 MB
        // release measurement. Keep a bounded regression gate for those runners.
        assert!(
            overhead <= 1.25,
            "{label}: digest raised median runtime by more than 25%"
        );

        let cells = (0..10).map(|i| format!("BUF{i}")).collect();
        let progress = ParseProgress::default();
        crate::threads::set_threads(Some(1)).unwrap();
        let selected = parse_file_document_filtered(
            path.to_str().unwrap(),
            Some(&CellFilter::Names(cells)),
            true,
            Some(&progress),
        );
        crate::threads::set_threads(None).unwrap();
        let selected = selected.unwrap();
        assert_eq!(selected.cells.len(), 10);
        assert_eq!(selected.digest.as_deref(), Some(expected.as_str()));
        assert_eq!(
            selected.render_source_text().unwrap().len(),
            selected.source_len
        );
        if path.extension().is_some_and(|ext| ext == "lib") {
            let mut source = fs::OpenOptions::new().write(true).open(&path).unwrap();
            source.write_all(b"L").unwrap();
            assert!(matches!(
                selected.render_source_text(),
                Err(WriteError::Changed(_))
            ));
        }
    }
}
