//! Terminal drawing for the stages of `rift update`.

use std::fmt;
use std::sync::{Mutex, PoisonError};

use indicatif::{ProgressBar, ProgressState, ProgressStyle};
use semver::Version;

use crate::style::{
    Format, Glyph, Output, SPINNER_TICK, StatusLine, Stream, Verbosity, log_prefix, status_target,
};
use crate::update::{UpdateProgress, UpdateStage};

/// Download line drawn when the response declared the archive's size.
const SIZED_DOWNLOAD_TEMPLATE: &str = "{msg}  [{bar}]  {bytes} / {total_bytes}";
/// Download line drawn when the response declared no size.
const UNSIZED_DOWNLOAD_TEMPLATE: &str = "{msg}  {bytes}";
/// Decimal byte units, smallest first.
const BYTE_UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
/// Step between two adjacent entries of `BYTE_UNITS`.
const BYTE_UNIT_STEP: u64 = 1000;

/// Renders a byte count the way GitHub sizes a release asset.
///
/// Decimal, not binary: the release page and the release API report asset
/// sizes in powers of ten, so a rendered size matches what the operator
/// reads there. One fraction digit is kept and a whole value drops it, so
/// the forms are `12.3 MB`, `640 KB`, and `12 B`.
pub(crate) fn rendered_bytes(bytes: u64) -> String {
    let mut value = bytes;
    let mut remainder = 0;
    let mut unit = 0;
    while value >= BYTE_UNIT_STEP && unit + 1 < BYTE_UNITS.len() {
        remainder = value % BYTE_UNIT_STEP;
        value /= BYTE_UNIT_STEP;
        unit += 1;
    }
    let tenths = remainder / 100;
    let name = BYTE_UNITS[unit];
    if tenths == 0 {
        format!("{value} {name}")
    } else {
        format!("{value}.{tenths} {name}")
    }
}

/// Where an update writes a finished stage line when spinners cannot run.
type StageSink = Box<dyn Fn(&str) + Send + Sync>;

/// Draws one update stage at a time on stderr.
///
/// On a terminal that redraws, a running stage is a spinner and its finished line stays.
/// Where spinners cannot run, each finished stage prints once with the `[rift][HH:MM:SS]`
/// prefix; `--quiet` and `--json` print none.
pub(crate) struct TerminalProgress {
    output: Output,
    sink: StageSink,
    line: Mutex<StageLine>,
}

impl TerminalProgress {
    /// Starts with no line drawn, writing through `output`'s stderr.
    pub(crate) fn new(output: Output) -> Self {
        Self::with_sink(
            output,
            Box::new(move |text| output.write_text(Stream::Stderr, text)),
        )
    }

    fn with_sink(output: Output, sink: StageSink) -> Self {
        Self {
            output,
            sink,
            line: Mutex::new(StageLine {
                drawn: ProgressBar::hidden(),
                on_screen: false,
                latest: None,
                received_bytes: None,
            }),
        }
    }

    /// Whether stage lines print at all.
    fn shows(&self) -> bool {
        self.output.stderr.format == Format::Human
            && self.output.stderr.verbosity != Verbosity::Quiet
    }

    /// Whether a running stage draws a spinner that its finished line replaces.
    fn redraws(&self) -> bool {
        self.shows() && self.output.stderr.redraw
    }

    /// Shows `line` as the running stage.
    fn start(&self, stage: &mut StageLine, line: &StatusLine) {
        if self.redraws() {
            stage.start(line.render(self.output.stderr));
        }
    }

    /// Leaves `line` as the finished stage.
    fn finish(&self, stage: &StageLine, line: &StatusLine) {
        let rendered = line.render(self.output.stderr);
        if self.redraws() {
            stage.finish(rendered);
        } else if self.shows() {
            (self.sink)(&format!("{}{rendered}\n", log_prefix()));
        }
    }
}

impl UpdateProgress for TerminalProgress {
    fn report(&self, stage: UpdateStage) {
        let mut line = self.line.lock().unwrap_or_else(PoisonError::into_inner);
        match stage {
            UpdateStage::CheckingRelease => self.start(&mut line, &checking_release()),
            UpdateStage::ReleaseFound { latest } => {
                self.finish(
                    &line,
                    &StatusLine::new(Glyph::Info)
                        .text("Latest release: ")
                        .value(format!("v{latest}")),
                );
                line.latest = Some(latest);
            }
            UpdateStage::Downloading {
                received_bytes,
                total_bytes,
            } => {
                if self.redraws() {
                    line.download(&self.output, received_bytes, total_bytes);
                } else {
                    line.received_bytes = Some(received_bytes);
                }
            }
            UpdateStage::Verifying => {
                let downloaded = rendered_bytes(line.received_bytes.unwrap_or(0));
                self.finish(
                    &line,
                    &StatusLine::new(Glyph::Get)
                        .text("Downloaded ")
                        .value(downloaded),
                );
                self.start(
                    &mut line,
                    &StatusLine::new(Glyph::Check).text("Verifying the checksum..."),
                );
            }
            UpdateStage::Extracting => {
                self.finish(
                    &line,
                    &StatusLine::new(Glyph::Check).text("Checksum verified"),
                );
                self.start(
                    &mut line,
                    &StatusLine::new(Glyph::Data).text("Extracting the binary..."),
                );
            }
            UpdateStage::Installing => {
                self.finish(
                    &line,
                    &StatusLine::new(Glyph::Data).text("Binary extracted"),
                );
                self.start(
                    &mut line,
                    &StatusLine::new(Glyph::Start).text("Installing..."),
                );
            }
            UpdateStage::Installed => {
                self.finish(&line, &StatusLine::new(Glyph::Start).text("Installed"));
            }
        }
    }
}

impl Drop for TerminalProgress {
    /// Ends the last redrawn stage line with a newline, so whatever prints next, the outcome
    /// or a hint, starts on a line of its own.
    fn drop(&mut self) {
        let line = self.line.get_mut().unwrap_or_else(PoisonError::into_inner);
        if !line.on_screen {
            return;
        }
        if !line.drawn.is_finished() {
            line.drawn.abandon();
        }
        (self.sink)("\n");
    }
}

/// The line drawn while the latest release is being looked up.
pub(crate) fn checking_release() -> StatusLine {
    StatusLine::new(Glyph::Info).text("Checking the latest rift release...")
}

/// The stderr line an update draws on, and what labels it.
struct StageLine {
    drawn: ProgressBar,
    /// Whether a redrawn line is on screen, so the stages end with a newline.
    on_screen: bool,
    latest: Option<Version>,
    received_bytes: Option<u64>,
}

impl StageLine {
    /// Replaces the drawn line with a spinner carrying `message`.
    fn start(&mut self, message: String) {
        self.close();
        let spinner = ProgressBar::with_draw_target(None, status_target())
            .with_style(ProgressStyle::default_spinner())
            .with_message(message);
        spinner.enable_steady_tick(SPINNER_TICK);
        self.drawn = spinner;
        self.on_screen = true;
    }

    /// Drops the drawn line, which ends it, before another line is drawn below it.
    fn close(&mut self) {
        self.drawn = ProgressBar::hidden();
    }

    /// Closes the drawn line with the text the finished stage leaves behind.
    fn finish(&self, message: String) {
        self.drawn.finish_with_message(message);
    }

    /// Opens the byte bar on the first report, then advances it.
    fn download(&mut self, output: &Output, received_bytes: u64, total_bytes: Option<u64>) {
        if self.received_bytes.is_none() {
            self.close();
            self.drawn = download_bar(output, self.latest.as_ref(), total_bytes);
            self.on_screen = true;
        }
        self.received_bytes = Some(received_bytes);
        self.drawn.set_position(received_bytes);
    }
}

/// One byte bar for the archive download, sized when the total is known.
fn download_bar(
    output: &Output,
    latest: Option<&Version>,
    total_bytes: Option<u64>,
) -> ProgressBar {
    let bar = ProgressBar::with_draw_target(total_bytes, status_target()).with_style(stage_style(
        match total_bytes {
            Some(_) => SIZED_DOWNLOAD_TEMPLATE,
            None => UNSIZED_DOWNLOAD_TEMPLATE,
        },
    ));
    let line = StatusLine::new(Glyph::Get).text("Downloading rift");
    let line = match latest {
        Some(version) => line.text(" ").value(format!("v{version}")),
        None => line,
    };
    bar.set_message(line.render(output.stderr));
    bar
}

/// Compiles one bar template, rendering byte counts through `rendered_bytes`.
///
/// The `bytes` and `total_bytes` keys are bound here so the bar and the
/// finished line report one set of units. A template the parser refuses
/// falls back to the built-in bar.
fn stage_style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .with_key(
            "bytes",
            |state: &ProgressState, writer: &mut dyn fmt::Write| {
                let _ = writer.write_str(&rendered_bytes(state.pos()));
            },
        )
        .with_key(
            "total_bytes",
            |state: &ProgressState, writer: &mut dyn fmt::Write| {
                let _ = writer.write_str(&rendered_bytes(state.len().unwrap_or_default()));
            },
        )
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io;
    use std::sync::{Arc, Mutex, PoisonError};

    use indicatif::{ProgressBar, ProgressDrawTarget, TermLike};
    use semver::Version;
    use unicode_width::UnicodeWidthStr as _;

    use super::{TerminalProgress, checking_release, download_bar, rendered_bytes, stage_style};
    use crate::style::{Output, OutputStyle, Verbosity};
    use crate::update::{UpdateProgress, UpdateStage};

    /// A terminal keeping every frame a progress bar drew on it.
    ///
    /// A frame is everything written between two `flush` calls: indicatif
    /// flushes once per redraw, so each frame is exactly what one
    /// `draw_to_term` call sent, and its total cell width is what a real
    /// terminal would show before wrapping.
    #[derive(Debug, Clone)]
    pub(crate) struct RecordingTerminal {
        width: u16,
        frames: Arc<Mutex<Vec<String>>>,
        current_frame: Arc<Mutex<String>>,
    }

    impl RecordingTerminal {
        /// A terminal `width` columns wide, with no frames drawn yet.
        pub(crate) fn new(width: u16) -> Self {
            Self {
                width,
                frames: Arc::new(Mutex::new(Vec::new())),
                current_frame: Arc::new(Mutex::new(String::new())),
            }
        }

        /// Every completed frame, oldest first.
        pub(crate) fn frames(&self) -> Vec<String> {
            self.frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// Every byte drawn across every frame, concatenated.
        fn drawn(&self) -> String {
            self.frames().concat()
        }
    }

    impl Default for RecordingTerminal {
        fn default() -> Self {
            Self::new(120)
        }
    }

    impl TermLike for RecordingTerminal {
        fn width(&self) -> u16 {
            self.width
        }

        fn move_cursor_up(&self, _lines: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_down(&self, _lines: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_right(&self, _columns: usize) -> io::Result<()> {
            Ok(())
        }

        fn move_cursor_left(&self, _columns: usize) -> io::Result<()> {
            Ok(())
        }

        fn write_line(&self, line: &str) -> io::Result<()> {
            self.write_str(line)
        }

        fn write_str(&self, text: &str) -> io::Result<()> {
            self.current_frame
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_str(text);
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            let mut current_frame = self
                .current_frame
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.frames
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(std::mem::take(&mut *current_frame));
            Ok(())
        }
    }

    /// Draws `bar` onto a recording terminal and returns what it wrote.
    fn drawn_line(bar: &ProgressBar, position: u64) -> String {
        let terminal = RecordingTerminal::default();
        bar.set_draw_target(ProgressDrawTarget::term_like(Box::new(terminal.clone())));
        bar.set_position(position);
        bar.force_draw();
        terminal.drawn()
    }

    #[test]
    fn unknown_terminal_width_prints_finished_stages_without_padding() {
        let stderr = crate::style::with_terminal_width(
            OutputStyle {
                redraw: true,
                ..OutputStyle::plain()
            },
            None,
        );
        let (progress, written) = recorded(Output {
            stderr,
            ..Output::plain()
        });
        progress.report(UpdateStage::ReleaseFound {
            latest: Version::new(0, 0, 26),
        });
        let written = written.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0].split_once("] ").expect("timestamp").1,
            "🔍 Latest release: v0.0.26\n"
        );
    }

    #[test]
    fn a_measured_terminal_width_keeps_redraws_enabled() {
        let expected = OutputStyle {
            redraw: true,
            ..OutputStyle::plain()
        };
        assert_eq!(
            crate::style::with_terminal_width(expected, Some(WIDE_TERMINAL_WIDTH)),
            OutputStyle {
                width: Some(usize::from(WIDE_TERMINAL_WIDTH)),
                ..expected
            }
        );
    }

    #[test]
    fn byte_counts_render_in_decimal_units() {
        assert_eq!(rendered_bytes(0), "0 B");
        assert_eq!(rendered_bytes(12), "12 B");
        assert_eq!(rendered_bytes(999), "999 B");
        assert_eq!(rendered_bytes(1_000), "1 KB");
        assert_eq!(rendered_bytes(640_000), "640 KB");
        assert_eq!(rendered_bytes(12_300_000), "12.3 MB");
        assert_eq!(rendered_bytes(u64::MAX), "18.4 EB");
    }

    #[test]
    fn a_sized_download_draws_received_and_total_bytes() {
        let bar = download_bar(
            &Output::plain(),
            Some(&Version::new(0, 0, 26)),
            Some(45_100_000),
        );
        let drawn = drawn_line(&bar, 12_300_000);
        assert!(drawn.contains("📥 Downloading rift v0.0.26"), "{drawn}");
        assert!(drawn.contains("12.3 MB / 45.1 MB"), "{drawn}");
    }

    #[test]
    fn an_unsized_download_draws_a_byte_counter() {
        let bar = download_bar(&Output::plain(), None, None);
        let drawn = drawn_line(&bar, 640_000);
        assert!(drawn.contains("📥 Downloading rift"), "{drawn}");
        assert!(drawn.contains("640 KB"), "{drawn}");
    }

    #[test]
    fn a_refused_template_falls_back_to_the_built_in_bar() {
        let bar = ProgressBar::new(10).with_style(stage_style("{bytes:x}"));
        let drawn = drawn_line(&bar, 5);
        assert!(drawn.contains("5/10"), "{drawn}");
    }

    /// Every stage of an update that downloads `v0.0.26` in two reports.
    fn every_stage() -> Vec<UpdateStage> {
        vec![
            UpdateStage::CheckingRelease,
            UpdateStage::ReleaseFound {
                latest: Version::new(0, 0, 26),
            },
            UpdateStage::Downloading {
                received_bytes: 1,
                total_bytes: Some(2_000_000),
            },
            UpdateStage::Downloading {
                received_bytes: 2_000_000,
                total_bytes: Some(2_000_000),
            },
            UpdateStage::Verifying,
            UpdateStage::Extracting,
            UpdateStage::Installing,
            UpdateStage::Installed,
        ]
    }

    /// A progress writing its stage lines into the returned list.
    fn recorded(output: Output) -> (TerminalProgress, Arc<Mutex<Vec<String>>>) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&written);
        let progress = TerminalProgress::with_sink(
            output,
            Box::new(move |text| {
                sink.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(text.to_owned());
            }),
        );
        (progress, written)
    }

    #[test]
    fn redrawn_stages_end_with_a_newline_before_the_outcome() {
        let stderr = crate::style::with_terminal_width(
            OutputStyle {
                redraw: true,
                ..OutputStyle::plain()
            },
            Some(WIDE_TERMINAL_WIDTH),
        );
        let (progress, written) = recorded(Output {
            stderr,
            ..Output::plain()
        });
        for stage in every_stage() {
            progress.report(stage);
        }
        assert!(
            written
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
        drop(progress);
        assert_eq!(
            *written.lock().unwrap_or_else(PoisonError::into_inner),
            ["\n"]
        );

        let (progress, written) = recorded(Output {
            stderr,
            ..Output::plain()
        });
        drop(progress);
        assert!(
            written
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty(),
            "nothing drawn needs no newline"
        );
    }

    #[test]
    fn a_pipe_reads_each_finished_stage_once_with_its_timestamp() {
        let (progress, written) = recorded(Output::plain());
        for stage in every_stage() {
            progress.report(stage);
        }
        let written = written.lock().unwrap_or_else(PoisonError::into_inner);
        let stages: Vec<&str> = written
            .iter()
            .map(|line| {
                assert!(line.starts_with("[rift]["), "{line}");
                line.split_once("] ").map_or("", |(_, stage)| stage)
            })
            .collect();
        assert_eq!(
            stages,
            [
                "🔍 Latest release: v0.0.26\n",
                "📥 Downloaded 2 MB\n",
                "🔐 Checksum verified\n",
                "📦 Binary extracted\n",
                "🚀 Installed\n",
            ]
        );
    }

    #[test]
    fn quiet_and_json_print_no_stage_line() {
        for stderr in [
            OutputStyle {
                verbosity: Verbosity::Quiet,
                ..OutputStyle::plain()
            },
            OutputStyle {
                format: crate::style::Format::Json,
                ..OutputStyle::plain()
            },
        ] {
            let (progress, written) = recorded(Output {
                stderr,
                ..Output::plain()
            });
            for stage in every_stage() {
                progress.report(stage);
            }
            assert!(
                written
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_empty()
            );
        }
    }

    #[test]
    fn every_stage_draws_off_a_terminal_without_output() {
        let (progress, _) = recorded(Output::plain());
        for stage in [
            UpdateStage::CheckingRelease,
            UpdateStage::ReleaseFound {
                latest: Version::new(0, 0, 26),
            },
            UpdateStage::Downloading {
                received_bytes: 1,
                total_bytes: Some(2),
            },
            UpdateStage::Downloading {
                received_bytes: 2,
                total_bytes: Some(2),
            },
            UpdateStage::Verifying,
            UpdateStage::Extracting,
            UpdateStage::Installing,
            UpdateStage::Installed,
        ] {
            progress.report(stage);
        }
    }

    /// A terminal column budget under the production message's real width, so
    /// the wide-char undercount defect this test guards against pads the
    /// drawn line past what a real terminal can show without wrapping.
    const NARROW_TERMINAL_WIDTH: u16 = 40;

    /// A terminal wide enough that a download frame fits on one row, so any
    /// frame drawn past this width is over-padding, never content wrapping.
    const WIDE_TERMINAL_WIDTH: u16 = 120;

    #[test]
    fn a_download_frame_never_pads_past_the_terminal_width() {
        let bar = download_bar(
            &Output::plain(),
            Some(&Version::new(0, 0, 30)),
            Some(14_100_000),
        );
        let terminal = RecordingTerminal::new(WIDE_TERMINAL_WIDTH);
        bar.set_draw_target(ProgressDrawTarget::term_like(Box::new(terminal.clone())));
        bar.set_position(1_365);
        bar.force_draw();

        // indicatif pads every drawn line to the terminal width and relies on
        // the terminal wrapping at that width instead of writing a newline. A
        // frame measuring wider than the terminal wraps onto a second row the
        // next redraw never clears, so the bar leaves one stale line behind
        // per redraw.
        let frames = terminal.frames();
        assert!(!frames.is_empty(), "the bar must draw at least one frame");
        for frame in &frames {
            let drawn_width = frame.width();
            assert!(
                drawn_width <= usize::from(WIDE_TERMINAL_WIDTH),
                "a drawn frame must fit the terminal: width={WIDE_TERMINAL_WIDTH}, \
                 drawn_width={drawn_width}, frame={frame:?}"
            );
        }
    }

    #[test]
    fn a_double_width_stage_message_never_overflows_a_narrow_terminal() {
        let spinner = ProgressBar::new_spinner()
            .with_message(checking_release().render(OutputStyle::plain()));
        let terminal = RecordingTerminal::new(NARROW_TERMINAL_WIDTH);
        spinner.set_draw_target(ProgressDrawTarget::term_like(Box::new(terminal.clone())));
        spinner.force_draw();

        // `unicode_width` measures independently of whatever indicatif chose
        // for its own padding: indicatif derives the padding from the same
        // function it would be compared against, so a comparison against
        // that same function fits by construction regardless of correctness.
        let frames = terminal.frames();
        assert!(
            !frames.is_empty(),
            "the spinner must draw at least one frame"
        );
        for frame in &frames {
            let drawn_width = frame.width();
            assert!(
                drawn_width <= usize::from(NARROW_TERMINAL_WIDTH),
                "a drawn frame must fit the terminal: width={NARROW_TERMINAL_WIDTH}, \
                 drawn_width={drawn_width}, frame={frame:?}"
            );
        }
    }
}
