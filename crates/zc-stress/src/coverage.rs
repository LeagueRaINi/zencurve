//! How much of its test set a stress tool has run (not upstream): the FFT sizes of an mprime
//! preset, the component tests of y-cruncher. Read from the tool's output while it runs, so
//! a [`zc_core::Coverage::FullPass`] test can stop as soon as one full pass is done.

use zc_core::CoverageReport;

/// Reads a tool's progress from its output lines (a backend's [`pass_tracker`]).
///
/// [`pass_tracker`]: crate::backend::StressBackend::pass_tracker
pub trait PassTracker: Send + std::fmt::Debug {
    /// One output line, without its line end (escape codes as the tool printed them).
    fn line(&mut self, line: &str);
    /// One full pass of the test set is done.
    fn full_pass(&self) -> bool;
    fn report(&self) -> CoverageReport;
}

/// At most this much of an unfinished line is kept: a tool that never ends its line cannot
/// grow the buffer without bound.
const MAX_PARTIAL: usize = 64 << 10;

/// A [`PassTracker`] fed raw output bytes as they arrive: complete lines go to the tracker,
/// an unfinished one waits for its end (or for [`PassWatch::finish`]).
#[derive(Debug)]
pub(crate) struct PassWatch {
    tracker: Box<dyn PassTracker>,
    partial: Vec<u8>,
}

impl PassWatch {
    pub(crate) fn new(tracker: Box<dyn PassTracker>) -> Self {
        Self {
            tracker,
            partial: Vec::new(),
        }
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|b| *b == b'\n') {
            let (head, tail) = rest.split_at(end);
            self.partial.extend_from_slice(head);
            self.flush();
            rest = tail.get(1..).unwrap_or_default();
        }
        self.partial.extend_from_slice(rest);
        if self.partial.len() > MAX_PARTIAL {
            self.partial.clear();
        }
    }

    /// The output ended: its last line counts even without a line end.
    pub(crate) fn finish(&mut self) {
        if !self.partial.is_empty() {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let line = String::from_utf8_lossy(&self.partial);
        self.tracker.line(line.trim_end_matches('\r'));
        self.partial.clear();
    }

    pub(crate) fn full_pass(&self) -> bool {
        self.tracker.full_pass()
    }

    pub(crate) fn report(&self) -> CoverageReport {
        self.tracker.report()
    }
}

/// One coverage for a test that ran several lanes: the lane that got least far (a full pass
/// only when every lane finished one).
pub(crate) fn least(reports: impl IntoIterator<Item = CoverageReport>) -> Option<CoverageReport> {
    reports
        .into_iter()
        .min_by_key(|r| (r.full_pass, r.units_done.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct Lines(Vec<String>);

    impl PassTracker for Lines {
        fn line(&mut self, line: &str) {
            self.0.push(line.to_string());
        }
        fn full_pass(&self) -> bool {
            false
        }
        fn report(&self) -> CoverageReport {
            CoverageReport {
                units_done: self.0.clone(),
                ..CoverageReport::default()
            }
        }
    }

    /// Lines split across reads arrive whole and once; the last one counts at the end.
    #[test]
    fn lines_arrive_whole_however_the_output_is_cut() {
        let mut watch = PassWatch::new(Box::new(Lines::default()));
        for chunk in [
            "Test 1, FFT le",
            "ngth 40K\r\nSelf-test 40K",
            " passed!\n\nTest 2",
            "",
        ] {
            watch.feed(chunk.as_bytes());
        }
        assert_eq!(
            watch.report().units_done,
            ["Test 1, FFT length 40K", "Self-test 40K passed!", ""]
        );
        watch.finish();
        assert_eq!(
            watch.report().units_done.last().map(String::as_str),
            Some("Test 2")
        );
    }
}
