use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

use super::ParseError;

/// Per-call counters. The Python caller samples these independently of the
/// native workers, so reporting never takes a parser lock or occupies a worker.
#[doc(hidden)]
#[derive(Default)]
pub struct ParseProgress {
    pub(super) read: AtomicUsize,
    pub(super) read_len: AtomicUsize,
    pub(super) inflated: AtomicUsize,
    pub(super) inflate_len: AtomicUsize,
    pub(super) scanned: AtomicUsize,
    pub(super) parsed: AtomicUsize,
    pub(super) source_len: AtomicUsize,
    cancelled: AtomicBool,
}

impl ParseProgress {
    pub const TOTAL: usize = 10_000;

    pub fn done(&self) -> usize {
        fn units(counter: &AtomicUsize, len: usize, weight: usize) -> usize {
            if len == 0 {
                return 0;
            }
            let done = counter.load(Relaxed).min(len);
            ((done as u128 * weight as u128) / len as u128) as usize
        }

        let read_len = self.read_len.load(Relaxed);
        let inflate_len = self.inflate_len.load(Relaxed);
        let source_len = self.source_len.load(Relaxed);
        let done = units(&self.read, read_len, 500)
            + units(&self.inflated, inflate_len, 2500)
            + units(&self.scanned, source_len, 2000)
            + units(
                &self.parsed,
                source_len,
                if inflate_len == 0 { 7500 } else { 5000 },
            );
        done.min(Self::TOTAL - 1)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
    }

    pub(super) fn is_cancelled(progress: Option<&Self>) -> bool {
        progress.is_some_and(|p| p.cancelled.load(Relaxed))
    }

    pub(super) fn check_io(progress: Option<&Self>) -> io::Result<()> {
        if Self::is_cancelled(progress) {
            return Err(io::Error::other("Liberty parse cancelled"));
        }
        Ok(())
    }

    pub(super) fn check_parse(progress: Option<&Self>) -> Result<(), ParseError> {
        if Self::is_cancelled(progress) {
            return Err(ParseError::new(0, 0, "Liberty parse cancelled"));
        }
        Ok(())
    }
}

/// Count byte ranges without an atomic operation for every token. Independent
/// cursors can contribute to the same counter for parallel cell bodies.
pub(super) struct ProgressCursor<'a> {
    pub(super) progress: &'a ParseProgress,
    counter: &'a AtomicUsize,
    last: usize,
}

impl<'a> ProgressCursor<'a> {
    pub(super) fn new(progress: &'a ParseProgress, counter: &'a AtomicUsize, start: usize) -> Self {
        Self {
            progress,
            counter,
            last: start,
        }
    }

    pub(super) fn checkpoint(&mut self, pos: usize) -> Result<(), ParseError> {
        if pos.saturating_sub(self.last) >= 64 * 1024 {
            self.publish(pos)?;
        }
        Ok(())
    }

    pub(super) fn publish(&mut self, pos: usize) -> Result<(), ParseError> {
        ParseProgress::check_parse(Some(self.progress))?;
        self.counter
            .fetch_add(pos.saturating_sub(self.last), Relaxed);
        self.last = self.last.max(pos);
        Ok(())
    }

    /// A speculative parallel scan accounted for the bytes itself.
    pub(super) fn resume_at(&mut self, pos: usize) {
        self.last = self.last.max(pos);
    }
}
