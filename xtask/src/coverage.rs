//! Compares the lines two sets of LCOV reports cover.
//!
//! A set is one or more reports merged per line: a line is covered when any report
//! of the set gives it a nonzero count. Source files are named by the `SF:` path
//! exactly as the reports spell it, so both sets must come from checkouts at the
//! same path, as CI runners' are. A `TN:` test name may stand before a record; every
//! other record kind but `SF:`, `DA:` and `end_of_record` is read past.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

pub(crate) const USAGE: &str =
    "usage: cargo xtask coverage-compare --baseline <lcov>... --report <lcov>...";

/// A 1-based source line number, as an LCOV `DA:` record names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LineNumber(u32);

/// The covered lines of one set of reports, by source file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct CoveredLines(BTreeMap<String, BTreeSet<LineNumber>>);

/// A malformed report, with the file and line that broke it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReportError {
    report: PathBuf,
    line: usize,
    problem: &'static str,
}

impl fmt::Display for ReportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}: {}",
            self.report.display(),
            self.line,
            self.problem
        )
    }
}

impl std::error::Error for ReportError {}

impl CoveredLines {
    /// Reads and merges every report in `reports`.
    pub(crate) fn read(reports: &[PathBuf]) -> Result<Self, Box<dyn std::error::Error>> {
        let mut covered = Self::default();
        for report in reports {
            let text = std::fs::read_to_string(report)
                .map_err(|error| format!("{}: {error}", report.display()))?;
            covered.merge(report, &text)?;
        }
        Ok(covered)
    }

    /// Adds the lines one report's `text` covers. `report` names it in errors.
    pub(crate) fn merge(&mut self, report: &Path, text: &str) -> Result<(), ReportError> {
        let mut source: Option<&mut BTreeSet<LineNumber>> = None;
        for (index, line) in text.lines().enumerate() {
            let error = |problem| ReportError {
                report: report.to_owned(),
                line: index + 1,
                problem,
            };
            if let Some(path) = line.strip_prefix("SF:") {
                if source.is_some() {
                    return Err(error("source record opens inside another"));
                }
                if path.is_empty() {
                    return Err(error("source record names no file"));
                }
                source = Some(self.0.entry(path.to_owned()).or_default());
            } else if line == "end_of_record" {
                if source.take().is_none() {
                    return Err(error("record ends outside a source record"));
                }
            } else if let Some(fields) = line.strip_prefix("DA:") {
                let lines = source
                    .as_deref_mut()
                    .ok_or_else(|| error("line record outside a source record"))?;
                let (number, count) =
                    line_record(fields).ok_or_else(|| error("invalid line record"))?;
                if count > 0 {
                    lines.insert(number);
                }
            } else if source.is_none() && !line.is_empty() && !line.starts_with("TN:") {
                return Err(error("data outside a source record"));
            }
        }
        if source.is_some() {
            return Err(ReportError {
                report: report.to_owned(),
                line: text.lines().count(),
                problem: "report ends inside a source record",
            });
        }
        Ok(())
    }

    /// Counts the covered lines over every file.
    pub(crate) fn len(&self) -> usize {
        self.0.values().map(BTreeSet::len).sum()
    }

    /// Whether no file has a covered line.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.values().all(BTreeSet::is_empty)
    }

    /// The lines `self` covers and `other` does not.
    pub(crate) fn missing_from(&self, other: &Self) -> Self {
        let mut missing = Self::default();
        for (file, lines) in &self.0 {
            let gap: BTreeSet<LineNumber> = match other.0.get(file) {
                Some(covered) => lines.difference(covered).copied().collect(),
                None => lines.clone(),
            };
            if !gap.is_empty() {
                missing.0.insert(file.clone(), gap);
            }
        }
        missing
    }
}

/// One line per file, its lines as ascending ranges: `path: 3-5, 9`.
impl fmt::Display for CoveredLines {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (file, lines) in self.0.iter().filter(|(_, lines)| !lines.is_empty()) {
            write!(formatter, "{file}:")?;
            let mut lines = lines.iter().map(|line| line.0).peekable();
            let mut separator = " ";
            while let Some(start) = lines.next() {
                let mut end = start;
                while lines
                    .next_if(|&next| Some(next) == end.checked_add(1))
                    .is_some()
                {
                    end += 1;
                }
                if start == end {
                    write!(formatter, "{separator}{start}")?;
                } else {
                    write!(formatter, "{separator}{start}-{end}")?;
                }
                separator = ", ";
            }
            writeln!(formatter)?;
        }
        Ok(())
    }
}

/// `<line>,<count>[,<checksum>]`; LLVM writes no checksum.
fn line_record(fields: &str) -> Option<(LineNumber, u64)> {
    let mut fields = fields.splitn(3, ',');
    let number = fields.next()?.parse::<u32>().ok().filter(|&n| n > 0)?;
    let count = fields.next()?.parse::<u64>().ok()?;
    Some((LineNumber(number), count))
}

/// The set a path argument joins: the one its last `--baseline` or `--report` opened.
#[derive(Clone, Copy)]
enum ReportSet {
    Baseline,
    Report,
}

/// The two report sets `coverage-compare` reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Comparison {
    baseline: Vec<PathBuf>,
    report: Vec<PathBuf>,
}

impl Comparison {
    /// Parses `--baseline <lcov>... --report <lcov>...`.
    pub(crate) fn parse(arguments: &[String]) -> Result<Self, &'static str> {
        let mut baseline: Option<Vec<PathBuf>> = None;
        let mut report: Option<Vec<PathBuf>> = None;
        let mut reading = None;
        for argument in arguments {
            match argument.as_str() {
                "--baseline" if baseline.is_none() => {
                    baseline = Some(Vec::new());
                    reading = Some(ReportSet::Baseline);
                }
                "--report" if report.is_none() => {
                    report = Some(Vec::new());
                    reading = Some(ReportSet::Report);
                }
                path if !path.starts_with("--") => {
                    let set = match reading.ok_or(USAGE)? {
                        ReportSet::Baseline => baseline.as_mut(),
                        ReportSet::Report => report.as_mut(),
                    };
                    set.ok_or(USAGE)?.push(PathBuf::from(path));
                }
                _ => return Err(USAGE),
            }
        }
        let (Some(baseline), Some(report)) = (baseline, report) else {
            return Err(USAGE);
        };
        if baseline.is_empty() || report.is_empty() {
            return Err(USAGE);
        }
        Ok(Self { baseline, report })
    }

    /// Reads both sets and fails naming every baseline line the report set leaves
    /// uncovered.
    pub(crate) fn run(&self) -> Result<String, Box<dyn std::error::Error>> {
        let baseline = CoveredLines::read(&self.baseline)?;
        let report = CoveredLines::read(&self.report)?;
        let missing = baseline.missing_from(&report);
        if !missing.is_empty() {
            return Err(format!(
                "{missing}{} of {} baseline lines are not covered by the report",
                missing.len(),
                baseline.len()
            )
            .into());
        }
        Ok(format!(
            "the report covers all {} baseline lines",
            baseline.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{Comparison, CoveredLines, ReportError, USAGE};

    fn covered(text: &str) -> CoveredLines {
        let mut lines = CoveredLines::default();
        lines
            .merge(Path::new("a.lcov"), text)
            .expect("a valid report");
        lines
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|&value| value.to_owned()).collect()
    }

    #[test]
    fn a_line_is_covered_when_its_count_is_nonzero() {
        let lines = covered(
            "TN:\nSF:/w/src/a.rs\nFN:1,f\nDA:1,3\nDA:2,0\nDA:4,1,abc\nLF:3\nLH:2\nend_of_record\n",
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(lines.to_string(), "/w/src/a.rs: 1, 4\n");
    }

    #[test]
    fn reports_of_one_set_merge_per_line() {
        let mut lines = covered("SF:/w/a.rs\nDA:1,1\nDA:2,0\nend_of_record\n");
        lines
            .merge(
                Path::new("b.lcov"),
                "SF:/w/a.rs\nDA:2,5\nend_of_record\nSF:/w/b.rs\nDA:7,1\nend_of_record\n",
            )
            .expect("a valid report");
        assert_eq!(lines.to_string(), "/w/a.rs: 1-2\n/w/b.rs: 7\n");
    }

    #[test]
    fn missing_lines_print_as_ranges_per_file() {
        let baseline = covered(
            "SF:/w/a.rs\nDA:1,1\nDA:2,1\nDA:3,1\nDA:5,1\nDA:9,1\nend_of_record\nSF:/w/b.rs\nDA:4,1\nend_of_record\nSF:/w/c.rs\nDA:1,1\nend_of_record\n",
        );
        let report =
            covered("SF:/w/a.rs\nDA:2,1\nend_of_record\nSF:/w/c.rs\nDA:1,1\nend_of_record\n");
        let missing = baseline.missing_from(&report);
        assert_eq!(missing.len(), 5);
        assert_eq!(missing.to_string(), "/w/a.rs: 1, 3, 5, 9\n/w/b.rs: 4\n");
        assert_eq!(report.missing_from(&baseline), CoveredLines::default());
    }

    #[test]
    fn consecutive_lines_join_into_one_range() {
        let lines = covered("SF:/w/a.rs\nDA:4,1\nDA:5,1\nDA:6,1\nDA:8,1\nDA:9,1\nend_of_record\n");
        assert_eq!(lines.to_string(), "/w/a.rs: 4-6, 8-9\n");
    }

    #[test]
    fn malformed_reports_name_the_file_and_line() {
        for (text, line, problem) in [
            ("DA:1,1\n", 1, "line record outside a source record"),
            (
                "SF:/w/a.rs\nSF:/w/b.rs\n",
                2,
                "source record opens inside another",
            ),
            ("SF:\n", 1, "source record names no file"),
            ("end_of_record\n", 1, "record ends outside a source record"),
            (
                "SF:/w/a.rs\nDA:x,1\nend_of_record\n",
                2,
                "invalid line record",
            ),
            (
                "SF:/w/a.rs\nDA:0,1\nend_of_record\n",
                2,
                "invalid line record",
            ),
            (
                "SF:/w/a.rs\nDA:3\nend_of_record\n",
                2,
                "invalid line record",
            ),
            (
                "SF:/w/a.rs\nDA:3,-1\nend_of_record\n",
                2,
                "invalid line record",
            ),
            ("TN:\nFN:1,f\n", 2, "data outside a source record"),
            (
                "SF:/w/a.rs\nDA:1,1\n",
                2,
                "report ends inside a source record",
            ),
        ] {
            let error = CoveredLines::default()
                .merge(Path::new("r.lcov"), text)
                .expect_err(text);
            assert_eq!(
                error,
                ReportError {
                    report: PathBuf::from("r.lcov"),
                    line,
                    problem
                }
            );
            assert_eq!(error.to_string(), format!("r.lcov:{line}: {problem}"));
        }
    }

    #[test]
    fn arguments_name_two_nonempty_sets() {
        let comparison = Comparison::parse(&arguments(&[
            "--baseline",
            "a.lcov",
            "b.lcov",
            "--report",
            "c.lcov",
        ]))
        .expect("two sets");
        assert_eq!(
            comparison,
            Comparison {
                baseline: vec![PathBuf::from("a.lcov"), PathBuf::from("b.lcov")],
                report: vec![PathBuf::from("c.lcov")],
            }
        );
        for invalid in [
            &[][..],
            &["a.lcov"],
            &["--baseline", "a.lcov"],
            &["--report", "a.lcov"],
            &["--baseline", "--report", "a.lcov"],
            &["--baseline", "a.lcov", "--report"],
            &[
                "--baseline",
                "a.lcov",
                "--baseline",
                "b.lcov",
                "--report",
                "c.lcov",
            ],
            &["--baseline", "a.lcov", "--report", "c.lcov", "--other"],
        ] {
            assert_eq!(
                Comparison::parse(&arguments(invalid)),
                Err(USAGE),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn the_comparison_fails_naming_every_uncovered_baseline_line() {
        let directory = tempfile::tempdir().expect("a directory");
        let write = |name: &str, text: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, text).expect("a report");
            path.to_string_lossy().into_owned()
        };
        let unit = write("unit.lcov", "SF:/w/a.rs\nDA:1,1\nDA:2,0\nend_of_record\n");
        let corpus = write("corpus.lcov", "SF:/w/a.rs\nDA:2,4\nend_of_record\n");
        let pull_request = write("pr.lcov", "SF:/w/a.rs\nDA:1,1\nDA:2,0\nend_of_record\n");

        let merged = Comparison::parse(&arguments(&[
            "--baseline",
            &unit,
            &corpus,
            "--report",
            &pull_request,
            &corpus,
        ]))
        .expect("two sets");
        assert_eq!(
            merged.run().expect("every line covered"),
            "the report covers all 2 baseline lines"
        );

        let alone = Comparison::parse(&arguments(&[
            "--baseline",
            &unit,
            &corpus,
            "--report",
            &pull_request,
        ]))
        .expect("two sets");
        assert_eq!(
            alone.run().expect_err("line 2 is uncovered").to_string(),
            "/w/a.rs: 2\n1 of 2 baseline lines are not covered by the report"
        );

        let absent = directory.path().join("absent.lcov");
        let unreadable = Comparison::parse(&arguments(&[
            "--baseline",
            &absent.to_string_lossy(),
            "--report",
            &unit,
        ]))
        .expect("two sets");
        assert!(
            unreadable
                .run()
                .expect_err("an absent report")
                .to_string()
                .starts_with(&format!("{}: ", absent.display()))
        );
    }
}
