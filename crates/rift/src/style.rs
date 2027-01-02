//! The one output layer every status line of the CLI goes through.
//!
//! A line is data: a [`Glyph`] naming the kind of step, then spans of text that each carry
//! an optional color [`Role`]. [`OutputStyle`] decides, per stream, whether color, glyphs,
//! and in-place redraws apply, and [`Output`] writes the rendered bytes through `anstream`.
//! The glyph set and the roles are closed: a command adds lines, never a glyph or a style.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use anstyle::{AnsiColor, Style};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle, TermLike};
use rift_core::visible;

/// Redraw interval of a spinner standing for a running stage.
pub(crate) const SPINNER_TICK: std::time::Duration = std::time::Duration::from_millis(80);

/// When color applies, as `--color` spells it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ColorChoice {
    #[default]
    Auto,
    Always,
    Never,
}

/// What shape a command's answer takes on stdout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Format {
    /// Status lines for an operator.
    #[default]
    Human,
    /// Exactly one JSON document.
    Json,
}

/// How much a command prints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Verbosity {
    /// The outcome's last line and errors only.
    Quiet,
    #[default]
    Normal,
    /// Detail lines the outcome carries.
    Verbose,
}

/// One of the two process streams a line goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// What one stream shows: color, glyphs, redraws, format, and verbosity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent switches one stream decides once"
)]
pub(crate) struct OutputStyle {
    /// Whether spans carry ANSI styles.
    pub(crate) color: bool,
    /// Whether a line starts with its emoji; otherwise its plain tag.
    pub(crate) glyphs: bool,
    /// Whether an operator watches the stream: a terminal outside `CI`.
    pub(crate) terminal: bool,
    /// Whether running stages update their line in place.
    pub(crate) redraw: bool,
    pub(crate) format: Format,
    pub(crate) verbosity: Verbosity,
    pub(crate) width: Option<usize>,
}

impl OutputStyle {
    /// A style with no color, emoji glyphs, and no redraws, as a pipe reads it.
    pub(crate) const fn plain() -> Self {
        Self {
            color: false,
            glyphs: true,
            terminal: false,
            redraw: false,
            format: Format::Human,
            verbosity: Verbosity::Normal,
            width: None,
        }
    }

    /// Decides one stream's style from the flags, whether the stream is a terminal, the
    /// platform, and the environment `lookup` answers.
    ///
    /// Color under `auto`: off when `NO_COLOR` is set and not empty, on when
    /// `CLICOLOR_FORCE` is set and not empty, off when `CI` is set, otherwise on only on a
    /// terminal. Glyphs stay on in a pipe and drop to their plain tag only where the
    /// terminal cannot draw emoji (the rule `console` applies). Redraws need a terminal,
    /// no `CI`, and a `TERM` other than `dumb`. `--json` turns all three off.
    pub(crate) fn decide(
        choice: ColorChoice,
        format: Format,
        verbosity: Verbosity,
        terminal: bool,
        platform: Platform,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Self {
        let set = |name: &str| lookup(name).is_some_and(|value| !value.is_empty());
        let ci = lookup("CI").is_some();
        let human = format == Format::Human;
        let color = human
            && match choice {
                ColorChoice::Always => true,
                ColorChoice::Never => false,
                ColorChoice::Auto => {
                    !set("NO_COLOR") && (set("CLICOLOR_FORCE") || (!ci && terminal))
                }
            };
        let watched = human && terminal && !ci;
        let redraw = watched && lookup("TERM").is_none_or(|term| term != "dumb");
        Self {
            color,
            glyphs: human && platform.draws_emoji(&lookup),
            terminal: watched,
            redraw,
            format,
            verbosity,
            width: None,
        }
    }

    /// Decides the style of `stream` in this process.
    pub(crate) fn of_process(
        choice: ColorChoice,
        format: Format,
        verbosity: Verbosity,
        stream: Stream,
    ) -> Self {
        let terminal = match stream {
            Stream::Stdout => io::stdout().is_terminal(),
            Stream::Stderr => io::stderr().is_terminal(),
        };
        let style = Self::decide(
            choice,
            format,
            verbosity,
            terminal,
            Platform::CURRENT,
            |name| std::env::var_os(name),
        );
        let term = match stream {
            Stream::Stdout => console::Term::stdout(),
            Stream::Stderr => console::Term::stderr(),
        };
        with_terminal_width(style, term.size_checked().map(|(_, width)| width))
    }
}

/// Terminal programs, as `TERM_PROGRAM` names them, known to open OSC 8 hyperlinks.
const HYPERLINK_TERM_PROGRAMS: [&str; 6] = [
    "iTerm.app",
    "WezTerm",
    "vscode",
    "ghostty",
    "Hyper",
    "terminology",
];

/// Terminal types, as `TERM` names them, known to open OSC 8 hyperlinks.
const HYPERLINK_TERMS: [&str; 3] = ["xterm-kitty", "alacritty", "alacritty-direct"];

/// First VTE version that opens OSC 8 hyperlinks, as `VTE_VERSION` spells it.
const HYPERLINK_VTE_VERSION_MIN: u32 = 5000;

impl OutputStyle {
    /// Whether a link renders as an OSC 8 hyperlink rather than its URL in parentheses.
    ///
    /// Hyperlinks need color, because a stream without color strips every escape and would
    /// drop the URL with it. `FORCE_HYPERLINK` set to anything but `0` turns them on, and
    /// set to `0` turns them off. Otherwise they need a watched terminal that is known to
    /// open them: Windows Terminal, a VTE 0.50 or later, Konsole, `DomTerm`, or one named by
    /// `TERM_PROGRAM` or `TERM`. Inside tmux or screen (`TMUX`, `STY`, or a `TERM` starting
    /// with `screen` or `tmux`) they stay off, since those drop the link by default even when
    /// the outer terminal's variables carry over. Any other terminal shows the URL.
    pub(crate) fn hyperlinks(self, lookup: impl Fn(&str) -> Option<OsString>) -> bool {
        if !self.color {
            return false;
        }
        if let Some(forced) = lookup("FORCE_HYPERLINK") {
            return forced != "0";
        }
        let multiplexed = lookup("TMUX").is_some()
            || lookup("STY").is_some()
            || lookup("TERM").is_some_and(|term| {
                let term = term.to_string_lossy();
                term.starts_with("screen") || term.starts_with("tmux")
            });
        if multiplexed {
            return false;
        }
        let named = |name: &str, known: &[&str]| {
            lookup(name).is_some_and(|value| known.iter().any(|known| value == *known))
        };
        self.terminal
            && (lookup("WT_SESSION").is_some()
                || lookup("KONSOLE_VERSION").is_some()
                || lookup("DOMTERM").is_some()
                || lookup("VTE_VERSION").is_some_and(|version| {
                    version
                        .to_str()
                        .and_then(|version| version.parse::<u32>().ok())
                        .is_some_and(|version| version >= HYPERLINK_VTE_VERSION_MIN)
                })
                || named("TERM_PROGRAM", &HYPERLINK_TERM_PROGRAMS)
                || named("TERM", &HYPERLINK_TERMS))
    }
}

/// Uses finished, unpadded lines when the terminal width cannot be measured.
pub(crate) fn with_terminal_width(mut output: OutputStyle, width: Option<u16>) -> OutputStyle {
    output.width = width.filter(|width| *width > 0).map(usize::from);
    output.redraw &= output.width.is_some();
    output
}

/// The operating system whose terminal rule decides whether emoji draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    MacOs,
    Windows,
    Other,
}

impl Platform {
    /// The platform this process was built for.
    pub(crate) const CURRENT: Self = if cfg!(target_os = "macos") {
        Self::MacOs
    } else if cfg!(windows) {
        Self::Windows
    } else {
        Self::Other
    };

    /// Whether the terminal draws emoji: always on macOS, under Windows Terminal
    /// (`WT_SESSION`) on Windows, and with a UTF-8 `LANG` elsewhere, the rule `console`
    /// 0.16 applies.
    fn draws_emoji(self, lookup: &impl Fn(&str) -> Option<OsString>) -> bool {
        match self {
            Self::MacOs => true,
            Self::Windows => lookup("WT_SESSION").is_some(),
            Self::Other => lookup("LANG").is_some_and(|lang| {
                lang.to_string_lossy()
                    .to_ascii_uppercase()
                    .ends_with("UTF-8")
            }),
        }
    }
}

/// The glyph a status line starts with, naming the kind of step.
///
/// Every glyph draws two columns wide. A glyph built with U+FE0F measures one column short on
/// a line `indicatif` pads, and the redraw leaves a stale line behind, so such a glyph
/// leads only lines written once, never a line a progress bar redraws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Glyph {
    Wait,
    Info,
    Data,
    Get,
    Check,
    Write,
    Clean,
    Start,
    Stop,
    Halt,
    Idle,
    Ok,
    Warn,
    Error,
    Hint,
    /// A worktree sync opens: the library of indexes.
    Library,
    /// A worktree the sync skips.
    Skip,
    /// A worktree that leaves the index.
    Eject,
    /// A note that a result is partial.
    Caution,
}

impl Glyph {
    /// Every glyph, in the order of the vocabulary.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 19] = [
        Self::Wait,
        Self::Info,
        Self::Data,
        Self::Get,
        Self::Check,
        Self::Write,
        Self::Clean,
        Self::Start,
        Self::Stop,
        Self::Halt,
        Self::Idle,
        Self::Ok,
        Self::Warn,
        Self::Error,
        Self::Hint,
        Self::Library,
        Self::Skip,
        Self::Eject,
        Self::Caution,
    ];

    /// The emoji drawn at the start of the line.
    pub(crate) const fn emoji(self) -> &'static str {
        match self {
            Self::Wait => "⏳",
            Self::Info => "🔍",
            Self::Data => "📦",
            Self::Get => "📥",
            Self::Check => "🔐",
            Self::Write => "✨",
            Self::Clean => "🧹",
            Self::Start => "🚀",
            Self::Stop => "🛑",
            Self::Halt => "✋",
            Self::Idle => "💤",
            Self::Ok => "✅",
            Self::Warn => "🚨",
            Self::Error => "❌",
            Self::Hint => "💡",
            Self::Library => "📚",
            Self::Skip => "⏭\u{FE0F}",
            Self::Eject => "⏏\u{FE0F}",
            Self::Caution => "⚠\u{FE0F}",
        }
    }

    /// The glyph's name, also its plain tag between brackets.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Wait => "wait",
            Self::Info => "info",
            Self::Data => "data",
            Self::Get => "get",
            Self::Check => "check",
            Self::Write => "write",
            Self::Clean => "clean",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Halt => "halt",
            Self::Idle => "idle",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Hint => "hint",
            Self::Library => "library",
            Self::Skip => "skip",
            Self::Eject => "eject",
            Self::Caution => "caution",
        }
    }

    /// The role text after this glyph takes when a span names none.
    const fn text_role(self) -> Option<Role> {
        match self {
            Self::Ok => Some(Role::Success),
            Self::Warn | Self::Caution => Some(Role::Warning),
            Self::Hint => Some(Role::Muted),
            _ => None,
        }
    }
}

/// The glyph leading each top-level command's description in `--help`, a vocabulary of its
/// own: one glyph per command, each one code point two columns wide.
pub(crate) const HELP_GLYPHS: [(&str, char); 6] = [
    ("config", '🔧'),
    ("mcp", '🔌'),
    ("index", '📚'),
    ("server", '🌐'),
    ("update", '🆕'),
    ("configure", '🧩'),
];

/// The styles of `--help`: section headings bold, literals in the command role, and
/// placeholders muted.
pub(crate) const fn help_styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .header(Style::new().bold())
        .usage(Style::new().bold())
        .literal(Role::Command.style())
        .placeholder(Role::Muted.style())
}

/// The color role of a span. The layer maps a role to one ANSI style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Success,
    Failure,
    Warning,
    Value,
    Command,
    Muted,
}

impl Role {
    /// Every role, in the order of the vocabulary.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 6] = [
        Self::Success,
        Self::Failure,
        Self::Warning,
        Self::Value,
        Self::Command,
        Self::Muted,
    ];

    /// The role's name.
    #[cfg(test)]
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Warning => "warning",
            Self::Value => "value",
            Self::Command => "command",
            Self::Muted => "muted",
        }
    }

    /// The ANSI style a span with this role carries.
    pub(crate) const fn style(self) -> Style {
        match self {
            Self::Success => AnsiColor::Green.on_default(),
            Self::Failure => AnsiColor::Red.on_default().bold(),
            Self::Warning => AnsiColor::Yellow.on_default(),
            Self::Value => Style::new().bold(),
            Self::Command => AnsiColor::Cyan.on_default(),
            Self::Muted => Style::new().dimmed(),
        }
    }
}

/// One run of text with an optional color role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) text: String,
    pub(crate) role: Option<Role>,
}

/// One status line: an optional glyph, then spans.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatusLine {
    glyph: Option<Glyph>,
    spans: Vec<Span>,
    hanging_indent: usize,
}

impl StatusLine {
    /// A line led by `glyph`.
    pub(crate) fn new(glyph: Glyph) -> Self {
        Self {
            glyph: Some(glyph),
            spans: Vec::new(),
            hanging_indent: 0,
        }
    }

    /// A line with no glyph, such as a table row or a detail line.
    pub(crate) fn bare() -> Self {
        Self::default()
    }

    /// Appends text in the role the glyph gives its text.
    #[must_use]
    pub(crate) fn text(self, text: impl Into<String>) -> Self {
        let role = self.glyph.and_then(Glyph::text_role);
        self.span(text, role)
    }

    /// Appends one value the line reports: an address, pid, path, count, or version. Its
    /// hidden characters are written as escapes ([`visible`]).
    #[must_use]
    pub(crate) fn value(self, text: impl Into<String>) -> Self {
        let text: String = text.into();
        self.span(visible(&text), Some(Role::Value))
    }

    /// Appends a command the operator can copy.
    #[must_use]
    pub(crate) fn command(self, text: impl Into<String>) -> Self {
        self.span(text, Some(Role::Command))
    }

    /// Appends text in `role`.
    #[must_use]
    pub(crate) fn styled(self, role: Role, text: impl Into<String>) -> Self {
        self.span(text, Some(role))
    }

    /// Appends `text` linking to `url` in the role the glyph gives its text: an OSC 8
    /// hyperlink when `hyperlink` holds, otherwise `text` followed by the URL in parentheses,
    /// so the link survives where the terminal cannot open it.
    #[must_use]
    pub(crate) fn link(self, text: &str, url: &str, hyperlink: bool) -> Self {
        let linked = if hyperlink {
            format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
        } else {
            format!("{text} ({url})")
        };
        self.text(linked)
    }

    /// Appends text with no role.
    #[must_use]
    pub(crate) fn plain(self, text: impl Into<String>) -> Self {
        self.span(text, None)
    }

    fn span(mut self, text: impl Into<String>, role: Option<Role>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            self.spans.push(Span { text, role });
        }
        self
    }

    /// The glyph leading the line, if any.
    pub(crate) const fn glyph(&self) -> Option<Glyph> {
        self.glyph
    }

    /// The line's spans, without the glyph.
    #[cfg(test)]
    pub(crate) fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// The line's text without glyph or style.
    #[cfg(test)]
    pub(crate) fn words(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }

    /// Indents wrapped continuations past a line's prefix.
    #[must_use]
    pub(crate) fn hanging_indent(mut self, width: usize) -> Self {
        self.hanging_indent = width;
        self
    }

    /// Wraps diagnostic lines to the terminal width, preserving roles and indentation.
    pub(crate) fn wrapped(self, width: Option<usize>) -> Vec<Self> {
        use unicode_width::UnicodeWidthChar as _;

        let mut lines = Vec::new();
        let characters: Vec<_> = self
            .spans
            .iter()
            .flat_map(|span| {
                span.text
                    .chars()
                    .map(move |character| (character, span.role))
            })
            .collect();
        let indent = characters
            .iter()
            .take_while(|(character, _)| *character == ' ')
            .count()
            .max(self.hanging_indent)
            .min(width.unwrap_or(usize::MAX).saturating_sub(1));
        let mut rest = characters;
        while !rest.is_empty() {
            let mut used = 0;
            let end = rest.iter().position(|(character, _)| {
                used += character.width().unwrap_or(0);
                width.is_some_and(|width| used > width)
            });
            let end = end.map_or(rest.len(), |end| {
                if rest[end].0.is_whitespace() {
                    return end;
                }
                rest[..end]
                    .iter()
                    .rposition(|(character, _)| character.is_whitespace())
                    .filter(|position| *position > indent)
                    .unwrap_or(end.max(indent + 1).min(rest.len()))
            });
            let mut line = Self::bare();
            for &(character, role) in &rest[..end] {
                if let Some(span) = line.spans.last_mut().filter(|span| span.role == role) {
                    span.text.push(character);
                } else {
                    line = line.span(character.to_string(), role);
                }
            }
            lines.push(line);
            rest.drain(..end);
            if !rest.is_empty() {
                let skipped = rest
                    .iter()
                    .take_while(|(character, _)| character.is_whitespace())
                    .count();
                rest.drain(..skipped);
                if indent > 0 && !rest.is_empty() {
                    rest.splice(..0, std::iter::repeat_n((' ', None), indent));
                }
            }
        }
        if lines.is_empty() {
            lines.push(Self::bare());
        }
        lines
    }

    /// The line as `style` shows it, without a line ending.
    pub(crate) fn render(&self, style: OutputStyle) -> String {
        let mut rendered = String::new();
        if let Some(glyph) = self.glyph {
            if style.glyphs {
                rendered.push_str(glyph.emoji());
            } else {
                let _ = write!(rendered, "[{}]", glyph.name());
            }
            rendered.push(' ');
        }
        for span in &self.spans {
            match span.role.filter(|_| style.color) {
                Some(role) => {
                    let ansi = role.style();
                    let _ = write!(rendered, "{ansi}{}{ansi:#}", span.text);
                }
                None => rendered.push_str(&span.text),
            }
        }
        rendered
    }
}

/// A completed command's outcome, as status lines and as the `--json` document.
pub(crate) trait Report {
    /// Whether the `--json` document opens with the `command` field. An outcome whose document
    /// is its own specified shape leaves it out.
    fn names_command(&self) -> bool {
        true
    }

    /// The outcome's stdout lines as `style` shows them.
    fn lines(&self, style: OutputStyle) -> Vec<StatusLine>;

    /// The outcome under `--quiet`; most commands keep only their final status.
    fn quiet_lines(&self, style: OutputStyle) -> Vec<StatusLine> {
        quiet(self.lines(style))
    }

    /// Lines `--verbose` adds after the outcome: facts the outcome carries that its lines
    /// leave out.
    fn details(&self) -> Vec<StatusLine> {
        Vec::new()
    }

    /// The outcome as the `--json` document, without its `command` field: an object
    /// whose `outcome` member names the variant in snake case.
    fn json(&self) -> serde_json::Value;
}

/// Whether the last stderr write was a command start line that progress can replace.
static START_LINE: AtomicBool = AtomicBool::new(false);

/// Writes rendered lines to stdout and stderr, each with its own style.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Output {
    pub(crate) stdout: OutputStyle,
    pub(crate) stderr: OutputStyle,
}

impl Output {
    /// The output of this process for the given flags.
    pub(crate) fn of_process(choice: ColorChoice, format: Format, verbosity: Verbosity) -> Self {
        Self {
            stdout: OutputStyle::of_process(choice, format, verbosity, Stream::Stdout),
            stderr: OutputStyle::of_process(choice, format, verbosity, Stream::Stderr),
        }
    }

    /// An output with no color and no redraws on either stream, as a pipe reads it.
    #[cfg(test)]
    pub(crate) const fn plain() -> Self {
        Self {
            stdout: OutputStyle::plain(),
            stderr: OutputStyle::plain(),
        }
    }

    /// The style of `stream`.
    pub(crate) const fn style(&self, stream: Stream) -> OutputStyle {
        match stream {
            Stream::Stdout => self.stdout,
            Stream::Stderr => self.stderr,
        }
    }

    /// Writes `lines` to `stream`, each rendered in that stream's style.
    pub(crate) fn write(&self, stream: Stream, lines: &[StatusLine]) {
        self.write_text(stream, &rendered(lines, self.style(stream)));
    }

    /// Writes a completed command's outcome on stdout: one JSON document whose first
    /// member is `command`, or the outcome's normal, quiet, or verbose lines.
    pub(crate) fn report(&self, command: &str, outcome: &dyn Report) {
        match self.stdout.format {
            Format::Json => {
                let mut document = serde_json::Map::new();
                if outcome.names_command() {
                    document.insert("command".to_owned(), command.into());
                }
                if let serde_json::Value::Object(fields) = outcome.json() {
                    document.extend(fields);
                }
                let document = serde_json::Value::Object(document);
                self.write_text(Stream::Stdout, &format!("{document}\n"));
            }
            Format::Human => {
                let lines = match self.stdout.verbosity {
                    Verbosity::Quiet => outcome.quiet_lines(self.stdout),
                    Verbosity::Verbose => {
                        let mut lines = outcome.lines(self.stdout);
                        lines.extend(outcome.details());
                        lines
                    }
                    Verbosity::Normal => outcome.lines(self.stdout),
                };
                self.write(Stream::Stdout, &lines);
            }
        }
    }

    /// Prints a command's start line before its first I/O operation. The first in-place
    /// progress frame replaces this row on a terminal.
    pub(crate) fn start_line(&self, line: &StatusLine) {
        if self.stderr.format != Format::Human || self.stderr.verbosity == Verbosity::Quiet {
            return;
        }
        let prefix = if self.stderr.redraw {
            String::new()
        } else {
            log_prefix()
        };
        self.write_text(
            Stream::Stderr,
            &format!("{prefix}{}\n", self.start_text(line)),
        );
        START_LINE.store(self.stderr.redraw, Ordering::Relaxed);
    }

    /// Keeps the start line on the one terminal row its progress frame will replace.
    fn start_text(&self, line: &StatusLine) -> String {
        let rendered = line.render(self.stderr);
        match self.stderr.width.filter(|_| self.stderr.redraw) {
            Some(width) => {
                console::truncate_str(&rendered, width.saturating_sub(1), "").into_owned()
            }
            None => rendered,
        }
    }

    /// Draws `line` with a spinner after it on stderr until the returned [`Spinner`] drops,
    /// which clears it. Draws nothing where stderr cannot redraw, under `--quiet`, or under
    /// `--json`.
    pub(crate) fn spinner(&self, line: &StatusLine) -> Spinner {
        if !self.stderr.redraw || self.stderr.verbosity == Verbosity::Quiet {
            return Spinner { drawn: None };
        }
        let drawn = ProgressBar::with_draw_target(None, status_target())
            .with_style(running_style())
            .with_message(line.render(self.stderr));
        drawn.enable_steady_tick(SPINNER_TICK);
        Spinner { drawn: Some(drawn) }
    }

    /// Writes `text` to `stream` as is; ANSI bytes are stripped when color is off.
    pub(crate) fn write_text(&self, stream: Stream, text: &str) {
        START_LINE.store(false, Ordering::Relaxed);
        let choice = if self.style(stream).color {
            anstream::ColorChoice::Always
        } else {
            anstream::ColorChoice::Never
        };
        // A closed stream has no reader left to tell.
        let _ = match stream {
            Stream::Stdout => {
                let mut writer = anstream::AutoStream::new(io::stdout().lock(), choice);
                writer
                    .write_all(text.as_bytes())
                    .and_then(|()| writer.flush())
            }
            Stream::Stderr => {
                let mut writer = anstream::AutoStream::new(io::stderr().lock(), choice);
                writer
                    .write_all(text.as_bytes())
                    .and_then(|()| writer.flush())
            }
        };
    }
}

/// The style of a running status line: the spinner, then the message cut to the width.
///
/// The message comes last so nothing is drawn after it: a line is never wider than the
/// terminal, whatever the message holds.
pub(crate) fn running_style() -> ProgressStyle {
    ProgressStyle::with_template("{spinner} {wide_msg}")
        .unwrap_or_else(|_| ProgressStyle::default_spinner())
}

/// The style of a finished status line: the message alone, cut to the width.
pub(crate) fn finished_style() -> ProgressStyle {
    ProgressStyle::with_template("{wide_msg}").unwrap_or_else(|_| ProgressStyle::default_spinner())
}

/// What happens to a stderr record while a status block is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlockRecords {
    /// Printed above the block through [`MultiProgress::suspend`]: `--verbose`.
    Suspend,
    /// Held until [`HeldRecords`] drops, which prints them below the block's output.
    Hold,
}

/// The status block drawn on stderr now, if any, and what its records do.
static STATUS_BLOCK: Mutex<Option<(Option<MultiProgress>, BlockRecords)>> = Mutex::new(None);

/// Records held while a block drew, at most [`HELD_RECORDS_MAX`], and the count of records
/// dropped past it.
static HELD_RECORDS: Mutex<(Vec<u8>, u64, u64)> = Mutex::new((Vec::new(), 0, 0));

/// Records one block holds; past it every later record is counted and dropped, so the held
/// records keep their order and a sync that logs about every file of a large tree does not
/// grow the process without bound.
const HELD_RECORDS_MAX: u64 = 1024;

/// Routes stderr records around `block`, or around status lines printed one per stage when
/// there is none, as `records` says until [`end_status_block`].
pub(crate) fn begin_status_block(block: Option<&MultiProgress>, records: BlockRecords) {
    *STATUS_BLOCK.lock().unwrap_or_else(PoisonError::into_inner) = Some((block.cloned(), records));
}

/// Writes stderr records straight to the stream again and lets the block's terminal drop.
/// Records held so far stay held.
pub(crate) fn end_status_block() {
    STATUS_BLOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
}

/// Releases the records held while a status block drew when it drops, on a return or
/// an unwind alike, into `sink`: the process's standard error outside tests.
pub(crate) struct HeldRecords<W: io::Write = io::Stderr> {
    output: Output,
    sink: W,
}

impl HeldRecords {
    /// A guard that prints the held records on standard error when it drops.
    pub(crate) fn new(output: Output) -> Self {
        Self {
            output,
            sink: io::stderr(),
        }
    }
}

impl<W: io::Write> Drop for HeldRecords<W> {
    /// Prints the held records, then one warn line counting the records dropped past the
    /// bound, if any.
    fn drop(&mut self) {
        let (held, _, dropped) =
            std::mem::take(&mut *HELD_RECORDS.lock().unwrap_or_else(PoisonError::into_inner));
        let _ = self.sink.write_all(&held);
        if dropped > 0 {
            let noun = if dropped == 1 {
                "more log record"
            } else {
                "more log records"
            };
            let line = StatusLine::new(Glyph::Warn)
                .value(thousands(dropped))
                .text(format!(" {noun} left out."));
            let _ = self
                .sink
                .write_all(rendered(&[line], self.output.stderr).as_bytes());
        }
        let _ = self.sink.flush();
    }
}

/// The process's standard error for log records. Each record arrives as one `write_all`;
/// while a status block is drawn it is held for later, or printed above the block.
pub(crate) struct RecordStderr;

impl RecordStderr {
    /// The writer the tracing runtime takes once per record.
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl io::Write for RecordStderr {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let block = STATUS_BLOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match block {
            Some((Some(block), BlockRecords::Suspend)) => {
                block.suspend(|| io::stderr().write_all(bytes))?;
            }
            Some((_, BlockRecords::Hold)) => {
                let mut held = HELD_RECORDS.lock().unwrap_or_else(PoisonError::into_inner);
                if held.2 == 0 && held.1 < HELD_RECORDS_MAX {
                    held.0.extend_from_slice(bytes);
                    held.1 += 1;
                } else {
                    held.2 = held.2.saturating_add(1);
                }
            }
            Some((None, BlockRecords::Suspend)) | None => {
                START_LINE.store(false, Ordering::Relaxed);
                io::stderr().write_all(bytes)?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

/// The draw target of status lines on stderr, refreshed at most 20 times a second.
pub(crate) fn status_target() -> ProgressDrawTarget {
    status_target_on(
        console::Term::buffered_stderr(),
        START_LINE.swap(false, Ordering::Relaxed),
    )
}

/// Hands the command's start row to its first in-place progress renderer.
fn status_target_on(terminal: impl TermLike + 'static, replace_start: bool) -> ProgressDrawTarget {
    ProgressDrawTarget::term_like_with_hz(
        Box::new(StatusTerminal::with_start_line(terminal, replace_start)),
        20,
    )
}

/// A terminal that ends each status line with an explicit line break.
///
/// indicatif pads every line with spaces to the full width and relies on the terminal
/// wrapping there. Where the width is off, or the terminal wraps as soon as the last
/// column is filled, lines run together or wrap twice, and each redraw lands below the
/// last instead of over it. Here indicatif sees one column less, so no line reaches the
/// last column, the padding becomes an erase to the end of the line, and the break before
/// the next line is written only when that line comes, so the cursor stays at the end of
/// the last line as indicatif expects. When the terminal is dropped with a line still open,
/// on every exit, finished or failed, it ends that line, so later text starts on a row of
/// its own.
///
/// The row tracking follows the call order of indicatif 0.18's `draw_to_term`: per line,
/// one `write_str` of the text, then one of the padding (empty when none is needed), then
/// a flush, with each frame opened by a cursor move, a `"\r"`, or `clear_line`. Check it
/// again when upgrading indicatif; `status_terminal_tests` guards it.
#[derive(Debug)]
pub(crate) struct StatusTerminal<T: TermLike> {
    inner: T,
    row: Mutex<StatusRow>,
    /// Whether the cursor stands after text on a line not yet ended.
    open: AtomicBool,
    /// Whether the first frame replaces the command's start row.
    replace_start: AtomicBool,
}

/// Where the cursor of a [`StatusTerminal`] stands in the frame indicatif is drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusRow {
    /// Placed by a cursor move or a flush: the next write lands where the cursor is.
    Placed,
    /// After a line's text: the next write is the padding indicatif adds to it.
    Written,
    /// After a line's padding: the next line must start on a new row.
    Ended,
}

impl<T: TermLike> StatusTerminal<T> {
    #[cfg(test)]
    pub(crate) fn new(inner: T) -> Self {
        Self::with_start_line(inner, false)
    }

    fn with_start_line(inner: T, replace_start: bool) -> Self {
        Self {
            inner,
            row: Mutex::new(StatusRow::Placed),
            open: AtomicBool::new(false),
            replace_start: AtomicBool::new(replace_start),
        }
    }

    fn place(&self) -> io::Result<()> {
        if self.replace_start.swap(false, Ordering::Relaxed) {
            self.inner.move_cursor_up(1)?;
            self.inner.clear_line()?;
        }
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = StatusRow::Placed;
        Ok(())
    }
}

impl<T: TermLike> TermLike for StatusTerminal<T> {
    fn width(&self) -> u16 {
        self.inner.width().saturating_sub(1).max(1)
    }

    fn height(&self) -> u16 {
        self.inner.height()
    }

    fn move_cursor_up(&self, n: usize) -> io::Result<()> {
        self.place()?;
        self.inner.move_cursor_up(n)
    }

    fn move_cursor_down(&self, n: usize) -> io::Result<()> {
        self.place()?;
        self.inner.move_cursor_down(n)
    }

    fn move_cursor_right(&self, n: usize) -> io::Result<()> {
        self.inner.move_cursor_right(n)
    }

    fn move_cursor_left(&self, n: usize) -> io::Result<()> {
        self.inner.move_cursor_left(n)
    }

    fn write_line(&self, s: &str) -> io::Result<()> {
        self.place()?;
        self.open.store(false, Ordering::Relaxed);
        self.inner.write_line(s)
    }

    fn write_str(&self, s: &str) -> io::Result<()> {
        if s == "\r" {
            self.place()?;
            return self.inner.write_str(s);
        }
        let mut row = self.row.lock().unwrap_or_else(PoisonError::into_inner);
        match *row {
            StatusRow::Written => {
                *row = StatusRow::Ended;
                self.inner.write_str("\x1b[K")
            }
            StatusRow::Ended => {
                *row = StatusRow::Written;
                self.open.store(true, Ordering::Relaxed);
                self.inner.write_str("\n")?;
                self.inner.write_str(s)
            }
            StatusRow::Placed => {
                *row = StatusRow::Written;
                self.open.store(true, Ordering::Relaxed);
                self.inner.write_str(s)
            }
        }
    }

    fn clear_line(&self) -> io::Result<()> {
        self.place()?;
        self.open.store(false, Ordering::Relaxed);
        self.inner.clear_line()
    }

    fn flush(&self) -> io::Result<()> {
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = StatusRow::Placed;
        self.inner.flush()
    }
}

impl<T: TermLike> Drop for StatusTerminal<T> {
    fn drop(&mut self) {
        if self.open.load(Ordering::Relaxed) {
            // Nothing is left to report a failed write to.
            let _ = self.inner.write_str("\n");
            let _ = self.inner.flush();
        }
    }
}

/// A spinner line on stderr, cleared when dropped.
#[derive(Debug)]
pub(crate) struct Spinner {
    drawn: Option<ProgressBar>,
}

impl Drop for Spinner {
    fn drop(&mut self) {
        if let Some(drawn) = self.drawn.take() {
            drawn.finish_and_clear();
        }
    }
}

/// A size on disk or in memory: megabytes with two decimals below one megabyte, then
/// decimal units with one decimal, as `rift index info` has always shown sizes.
pub(crate) fn size(bytes: u64) -> String {
    const BYTES_PER_MB: u64 = 1_000_000;
    if bytes >= BYTES_PER_MB {
        return crate::progress::rendered_bytes(bytes);
    }
    let hundredths = bytes / (BYTES_PER_MB / 100);
    format!("0.{hundredths:02} MB")
}

/// A table size rounded from bytes to exactly one decimal digit in decimal units.
pub(crate) fn table_size(bytes: u64) -> String {
    let round = |divisor| {
        let tenths = bytes / (divisor / 10);
        tenths + u64::from(bytes % (divisor / 10) >= divisor / 20)
    };
    let mut divisor = 1_000_000_u64;
    let mut unit = "MB";
    let mut rounded = round(divisor);
    for next in ["GB", "TB", "PB", "EB"] {
        if rounded < 10_000 {
            break;
        }
        divisor *= 1000;
        unit = next;
        rounded = round(divisor);
    }
    format!("{}.{} {unit}", rounded / 10, rounded % 10)
}

/// Rows of padded columns under a muted header, with no box drawing.
#[derive(Debug, Default)]
pub(crate) struct Table {
    header: Vec<&'static str>,
    right: Vec<bool>,
    rows: Vec<Vec<Span>>,
    units: Vec<usize>,
}

impl Table {
    /// A table with one column per `(name, right_aligned)` pair.
    pub(crate) fn new(columns: &[(&'static str, bool)]) -> Self {
        Self {
            header: columns.iter().map(|(name, _)| *name).collect(),
            right: columns.iter().map(|(_, right)| *right).collect(),
            rows: Vec::new(),
            units: Vec::new(),
        }
    }

    /// Aligns the number and unit separately within a size column.
    pub(crate) fn with_units(mut self, column: usize) -> Self {
        self.units.push(column);
        self
    }

    /// Appends one row; a cell is text with an optional role, its hidden characters written
    /// as escapes ([`visible`]).
    pub(crate) fn row(&mut self, cells: Vec<(String, Option<Role>)>) {
        self.rows.push(
            cells
                .into_iter()
                .map(|(text, role)| Span {
                    text: visible(&text).into_owned(),
                    role,
                })
                .collect(),
        );
    }

    /// The header line, then one line per row, each column padded to its widest cell.
    pub(crate) fn lines(&self) -> Vec<StatusLine> {
        use unicode_width::UnicodeWidthStr as _;

        // A row may hold more cells than the header names; its extra columns have no
        // header and align left.
        let columns = self
            .rows
            .iter()
            .map(Vec::len)
            .chain([self.header.len()])
            .max()
            .unwrap_or(0);
        let mut widths = vec![0; columns];
        for (column, name) in self.header.iter().enumerate() {
            widths[column] = name.width();
        }
        for row in &self.rows {
            for (column, cell) in row.iter().enumerate() {
                widths[column] = widths[column].max(cell.text.width());
            }
        }
        let mut unit_widths = vec![0; columns];
        let mut number_widths = vec![0; columns];
        for row in &self.rows {
            for &column in &self.units {
                if let Some(cell) = row.get(column)
                    && let Some((number, unit)) = cell.text.rsplit_once(' ')
                {
                    number_widths[column] = number_widths[column].max(number.width());
                    unit_widths[column] = unit_widths[column].max(unit.width());
                }
            }
        }
        for &column in &self.units {
            widths[column] = widths[column].max(number_widths[column] + 1 + unit_widths[column]);
        }
        // A line's last cell carries no trailing fill.
        let pad = |column: usize, text: &str, last: usize| {
            let fill = " ".repeat(widths[column].saturating_sub(text.width()));
            let right = self.right.get(column).copied().unwrap_or(false);
            match (right, column == last) {
                (true, _) => format!("{fill}{text}"),
                (false, true) => text.to_owned(),
                (false, false) => format!("{text}{fill}"),
            }
        };
        let mut header = StatusLine::bare();
        for (column, name) in self.header.iter().enumerate() {
            if column > 0 {
                header = header.plain("  ");
            }
            header = header.styled(Role::Muted, pad(column, name, self.header.len() - 1));
        }
        let mut lines = vec![header];
        for row in &self.rows {
            let mut line = StatusLine::bare();
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    line = line.plain("  ");
                }
                let text = if self.units.contains(&column)
                    && let Some((number, unit)) = cell.text.rsplit_once(' ')
                {
                    format!(
                        "{}{} {}{}",
                        " ".repeat(widths[column] - unit_widths[column] - 1 - number.width()),
                        number,
                        unit,
                        " ".repeat(unit_widths[column] - unit.width()),
                    )
                } else {
                    pad(column, &cell.text, row.len() - 1)
                };
                line = line.span(
                    if column + 1 == row.len() {
                        text.trim_end().to_owned()
                    } else {
                        text
                    },
                    cell.role,
                );
            }
            lines.push(line);
        }
        lines
    }
}

/// The prefix of a stage line written where spinners cannot run, so a log of the run reads
/// in order: `[rift][12:04:31] `.
pub(crate) fn log_prefix() -> String {
    let now = jiff::ZonedDateTime::now();
    format!("[rift][{}] ", now.strftime("%H:%M:%S"))
}

/// `lines` as `style` shows them, each ended by a newline.
pub(crate) fn rendered(lines: &[StatusLine], style: OutputStyle) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str(&line.render(style));
        text.push('\n');
    }
    text
}

/// The one line `--quiet` keeps: the last line led by a glyph other than the hint glyph, or
/// the last line with text when no line carries a glyph.
pub(crate) fn quiet(lines: Vec<StatusLine>) -> Vec<StatusLine> {
    let outcome = lines
        .iter()
        .rposition(|line| line.glyph().is_some_and(|glyph| glyph != Glyph::Hint))
        .or_else(|| lines.iter().rposition(|line| !line.spans.is_empty()));
    outcome
        .and_then(|index| lines.into_iter().nth(index))
        .into_iter()
        .collect()
}

/// A count with a comma between each group of three digits, as a terminal shows it.
pub(crate) fn thousands(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use unicode_width::UnicodeWidthChar as _;

    use super::{
        ColorChoice, Format, Glyph, OutputStyle, Platform, Role, StatusLine, Verbosity, thousands,
    };

    /// The environment of one decision, as name and value pairs.
    fn environment(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| map.get(name).cloned()
    }

    /// One decision on a platform whose glyph rule reads `LANG`, whatever this test runs on.
    fn decide(choice: ColorChoice, terminal: bool, pairs: &[(&str, &str)]) -> OutputStyle {
        decide_on(Platform::Other, choice, terminal, pairs)
    }

    fn decide_on(
        platform: Platform,
        choice: ColorChoice,
        terminal: bool,
        pairs: &[(&str, &str)],
    ) -> OutputStyle {
        OutputStyle::decide(
            choice,
            Format::Human,
            Verbosity::Normal,
            terminal,
            platform,
            environment(pairs),
        )
    }

    #[test]
    fn hyperlinks_need_color_and_a_known_terminal() {
        // (choice, terminal, environment, hyperlinks)
        type Case<'pair> = (ColorChoice, bool, Vec<(&'pair str, &'pair str)>, bool);
        let iterm = ("TERM_PROGRAM", "iTerm.app");
        let cases: Vec<Case<'_>> = vec![
            (ColorChoice::Auto, true, vec![iterm], true),
            (
                ColorChoice::Auto,
                true,
                vec![("TERM_PROGRAM", "Apple_Terminal")],
                false,
            ),
            (ColorChoice::Auto, true, vec![], false),
            (ColorChoice::Auto, true, vec![("WT_SESSION", "1")], true),
            (ColorChoice::Auto, true, vec![("TERM", "xterm-kitty")], true),
            (ColorChoice::Auto, true, vec![("VTE_VERSION", "6003")], true),
            (
                ColorChoice::Auto,
                true,
                vec![("VTE_VERSION", "4802")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("NO_COLOR", "1")],
                false,
            ),
            (ColorChoice::Never, true, vec![iterm], false),
            (ColorChoice::Auto, true, vec![iterm, ("CI", "true")], false),
            (ColorChoice::Always, false, vec![iterm], false),
            (
                ColorChoice::Always,
                false,
                vec![("FORCE_HYPERLINK", "1")],
                true,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("FORCE_HYPERLINK", "0")],
                false,
            ),
            (
                ColorChoice::Never,
                true,
                vec![("FORCE_HYPERLINK", "1")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("TMUX", "/tmp/tmux-1/default,1,0")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![("WT_SESSION", "1"), ("STY", "1.pts-0")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("TERM", "screen-256color")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("TERM", "tmux-256color")],
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![iterm, ("TMUX", "1"), ("FORCE_HYPERLINK", "1")],
                true,
            ),
        ];
        for (choice, terminal, pairs, expected) in cases {
            let style = decide(choice, terminal, &pairs);
            assert_eq!(
                style.hyperlinks(environment(&pairs)),
                expected,
                "{choice:?} terminal={terminal} {pairs:?}"
            );
        }
    }

    #[test]
    fn a_link_keeps_its_url_without_hyperlinks() {
        let line = StatusLine::new(Glyph::Hint).link("here", "https://example.com/a", false);
        assert_eq!(line.words(), "here (https://example.com/a)");
        let line = StatusLine::new(Glyph::Hint).link("here", "https://example.com/a", true);
        assert_eq!(
            line.words(),
            "\x1b]8;;https://example.com/a\x1b\\here\x1b]8;;\x1b\\"
        );
        assert_eq!(line.spans()[0].role, Some(Role::Muted));
    }

    #[test]
    fn a_spinner_frame_fits_a_fixed_terminal_width() {
        use crate::progress::tests::RecordingTerminal;

        let terminal = RecordingTerminal::new(40);
        let output = super::Output {
            stderr: OutputStyle {
                redraw: true,
                ..OutputStyle::plain()
            },
            ..super::Output::plain()
        };
        let spinner = output.spinner(
            &StatusLine::new(Glyph::Wait)
                .text("Waiting for a very long operation to finish in the workspace"),
        );
        let drawn = spinner.drawn.as_ref().expect("redrawing spinner");
        drawn.disable_steady_tick();
        drawn.set_style(drawn.style().tick_strings(&["*", "*"]));
        drawn.set_draw_target(indicatif::ProgressDrawTarget::term_like(Box::new(
            terminal.clone(),
        )));
        drawn.force_draw();
        assert_eq!(
            terminal.frames(),
            ["* ⏳ Waiting for a very long operation t"]
        );
    }

    #[test]
    fn every_glyph_is_two_columns_wide() {
        for glyph in Glyph::ALL {
            let emoji = glyph.emoji();
            assert_eq!(unicode_width::UnicodeWidthStr::width(emoji), 2, "{glyph:?}");
            assert!(
                emoji.chars().count() == 1 || emoji.ends_with('\u{FE0F}'),
                "{glyph:?}"
            );
        }
        let names: std::collections::BTreeSet<_> = Glyph::ALL.map(Glyph::name).into();
        assert_eq!(names.len(), Glyph::ALL.len(), "one name per glyph");
    }

    #[test]
    fn each_role_maps_to_its_ansi_bytes() {
        let rendered: Vec<(&str, String)> = Role::ALL
            .iter()
            .map(|role| (role.name(), role.style().render().to_string()))
            .collect();
        assert_eq!(
            rendered,
            [
                ("success", "\u{1b}[32m".to_owned()),
                ("failure", "\u{1b}[1m\u{1b}[31m".to_owned()),
                ("warning", "\u{1b}[33m".to_owned()),
                ("value", "\u{1b}[1m".to_owned()),
                ("command", "\u{1b}[36m".to_owned()),
                ("muted", "\u{1b}[2m".to_owned()),
            ]
        );
    }

    #[test]
    fn a_line_renders_its_glyph_roles_and_plain_form() {
        let line = StatusLine::new(Glyph::Ok)
            .text("rift server listening on ")
            .value("127.0.0.1:41873");
        let colored = OutputStyle {
            color: true,
            ..OutputStyle::plain()
        };
        assert_eq!(
            line.render(colored),
            "✅ \u{1b}[32mrift server listening on \u{1b}[0m\u{1b}[1m127.0.0.1:41873\u{1b}[0m"
        );
        assert_eq!(
            line.render(OutputStyle::plain()),
            "✅ rift server listening on 127.0.0.1:41873"
        );
        let tagged = OutputStyle {
            glyphs: false,
            ..OutputStyle::plain()
        };
        assert_eq!(
            line.render(tagged),
            "[ok] rift server listening on 127.0.0.1:41873"
        );
        assert_eq!(line.words(), "rift server listening on 127.0.0.1:41873");
    }

    /// One row of the decision table: the choice, whether the stream is a terminal, the
    /// environment, then the expected color and redraw.
    type Case<'pair> = (ColorChoice, bool, Vec<(&'pair str, &'pair str)>, bool, bool);

    #[test]
    fn the_decision_table_follows_the_stream_and_the_environment() {
        let utf8 = ("LANG", "en_US.UTF-8");
        // (choice, terminal, environment) -> (color, redraw)
        let cases: [Case<'_>; 10] = [
            (ColorChoice::Auto, true, vec![utf8], true, true),
            (ColorChoice::Auto, false, vec![utf8], false, false),
            (
                ColorChoice::Auto,
                true,
                vec![utf8, ("NO_COLOR", "1")],
                false,
                true,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![utf8, ("NO_COLOR", "")],
                true,
                true,
            ),
            (
                ColorChoice::Auto,
                false,
                vec![utf8, ("CLICOLOR_FORCE", "1")],
                true,
                false,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![utf8, ("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
                false,
                true,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![utf8, ("CI", "true")],
                false,
                false,
            ),
            (
                ColorChoice::Always,
                false,
                vec![utf8, ("NO_COLOR", "1")],
                true,
                false,
            ),
            (
                ColorChoice::Never,
                true,
                vec![utf8, ("CLICOLOR_FORCE", "1")],
                false,
                true,
            ),
            (
                ColorChoice::Auto,
                true,
                vec![utf8, ("TERM", "dumb")],
                true,
                false,
            ),
        ];
        for (choice, terminal, pairs, color, redraw) in cases {
            let style = decide(choice, terminal, &pairs);
            assert_eq!(
                (style.color, style.redraw),
                (color, redraw),
                "{choice:?} terminal={terminal} {pairs:?}"
            );
            assert!(style.glyphs, "glyphs stay in every human output: {pairs:?}");
        }
    }

    #[test]
    fn json_turns_color_glyphs_and_redraws_off() {
        let style = OutputStyle::decide(
            ColorChoice::Always,
            Format::Json,
            Verbosity::Normal,
            true,
            Platform::Other,
            environment(&[("LANG", "en_US.UTF-8")]),
        );
        assert!(!style.color && !style.glyphs && !style.redraw);
    }

    #[test]
    fn glyphs_follow_the_terminal_rule_of_each_platform() {
        let glyphs = |platform, pairs: &[(&str, &str)]| {
            decide_on(platform, ColorChoice::Auto, true, pairs).glyphs
        };
        assert!(!glyphs(Platform::Other, &[]));
        assert!(!glyphs(Platform::Other, &[("LANG", "C")]));
        assert!(glyphs(Platform::Other, &[("LANG", "C.utf-8")]));
        assert!(glyphs(Platform::MacOs, &[]));
        assert!(!glyphs(Platform::Windows, &[("LANG", "en_US.UTF-8")]));
        assert!(glyphs(Platform::Windows, &[("WT_SESSION", "1")]));
    }

    #[test]
    fn quiet_keeps_the_last_outcome_line_and_never_the_hint() {
        let lines = vec![
            StatusLine::new(Glyph::Idle).text("Rift server is not currently running in app."),
            StatusLine::new(Glyph::Hint).command("rift server start"),
            StatusLine::bare(),
        ];
        let kept = super::quiet(lines);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].glyph(), Some(Glyph::Idle));
        let bare = super::quiet(vec![
            StatusLine::bare().plain("first"),
            StatusLine::bare().plain("last"),
            StatusLine::bare(),
        ]);
        assert_eq!(bare[0].words(), "last");
        assert!(super::quiet(Vec::new()).is_empty());
    }

    #[test]
    fn a_value_and_a_cell_keep_a_path_with_hidden_characters_on_one_line() {
        let mut table = super::Table::new(&[("PATH", false), ("SIZE", true)]);
        table.row(vec![
            ("/work/a\nb".to_owned(), None),
            ("1 MB".to_owned(), None),
        ]);
        let mut lines = vec![StatusLine::bare().text("wrote ").value("/work/\u{202e}a")];
        lines.extend(table.lines());
        let text = super::rendered(&lines, OutputStyle::plain());
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.contains("wrote /work/\\u{202e}a\n"), "{text}");
        assert!(text.contains("/work/a\\nb  "), "{text}");
    }

    #[test]
    fn a_table_pads_columns_under_a_muted_header() {
        let mut table = super::Table::new(&[("WORKTREE", false), ("SIZE", true), ("SYNC", false)])
            .with_units(1);
        table.row(vec![
            ("/home/dev/project".to_owned(), None),
            ("9.8 MB".to_owned(), None),
            ("idle".to_owned(), None),
        ]);
        table.row(vec![
            ("/a".to_owned(), None),
            ("412.6 MB".to_owned(), None),
            ("syncing".to_owned(), Some(Role::Warning)),
        ]);
        let plain: Vec<String> = table
            .lines()
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(
            plain,
            [
                "WORKTREE               SIZE  SYNC",
                "/home/dev/project    9.8 MB  idle",
                "/a                 412.6 MB  syncing",
            ]
        );
        assert_eq!(table.lines()[0].spans()[0].role, Some(Role::Muted));
    }

    #[test]
    fn a_row_longer_than_the_header_keeps_its_extra_cells() {
        let mut table = super::Table::new(&[("NAME", false)]);
        table.row(vec![
            ("a".to_owned(), None),
            ("extra".to_owned(), None),
            ("tail".to_owned(), Some(Role::Muted)),
        ]);
        table.row(vec![("longer name".to_owned(), None)]);
        let plain: Vec<String> = table
            .lines()
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(plain, ["NAME", "a            extra  tail", "longer name"]);
    }

    #[test]
    fn a_table_aligns_tree_paths_sizes_and_missing_counts() {
        let mut table = super::Table::new(&[
            ("PATH", false),
            ("SIZE", true),
            ("SYMBOLS", true),
            ("EDGES", true),
            ("SYNC", false),
        ])
        .with_units(1);
        for (path, bytes, symbols, edges) in [
            ("/work/project", 1_500_000_000, "151,711", "2,323"),
            ("├── cloud", 23_400_000, "\u{2014}", "\u{2014}"),
            ("└── oss", 1_300_000_000, "300,152", "195,661"),
            ("    ├── :dev", 40_200_000, "2,958", "14,167"),
            ("    └── :docs", 27_000_000, "\u{2014}", "\u{2014}"),
        ] {
            table.row(vec![
                (path.to_owned(), None),
                (super::table_size(bytes), None),
                (symbols.to_owned(), None),
                (edges.to_owned(), None),
                ("idle".to_owned(), None),
            ]);
        }
        let plain: Vec<_> = table
            .lines()
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(
            plain,
            [
                "PATH              SIZE  SYMBOLS    EDGES  SYNC",
                "/work/project   1.5 GB  151,711    2,323  idle",
                "├── cloud      23.4 MB        \u{2014}        \u{2014}  idle",
                "└── oss         1.3 GB  300,152  195,661  idle",
                "    ├── :dev   40.2 MB    2,958   14,167  idle",
                "    └── :docs  27.0 MB        \u{2014}        \u{2014}  idle",
            ]
        );
        assert!(plain.iter().all(|line| !line.ends_with(' ')));
        assert_eq!(super::table_size(0), "0.0 MB");
        assert_eq!(super::table_size(123_456), "0.1 MB");
        assert_eq!(super::table_size(999_960_000), "1.0 GB");
        assert_eq!(super::table_size(999_999_999_999), "1.0 TB");
        assert_eq!(super::table_size(1_960_000_000), "2.0 GB");
        assert_eq!(super::table_size(1_949_999_999), "1.9 GB");
        assert_eq!(super::table_size(1_950_000_000), "2.0 GB");
    }

    #[test]
    fn table_columns_measure_wide_and_combining_characters_and_align_unit_slots() {
        let mut table = super::Table::new(&[("PATH", false), ("SIZE", true)]).with_units(1);
        table.row(vec![
            ("├── 界".to_owned(), None),
            ("9.0 B".to_owned(), None),
        ]);
        table.row(vec![
            ("│   e\u{301}".to_owned(), None),
            ("12.0 MB".to_owned(), None),
        ]);
        let plain: Vec<_> = table
            .lines()
            .iter()
            .map(|line| line.render(OutputStyle::plain()))
            .collect();
        assert_eq!(
            plain,
            [
                "PATH       SIZE",
                "├── 界   9.0 B",
                "│   e\u{301}   12.0 MB"
            ]
        );
        assert!(plain.iter().all(|line| !line.ends_with(' ')));
    }

    #[test]
    fn sizes_use_megabytes_or_larger_units() {
        assert_eq!(super::size(0), "0.00 MB");
        assert_eq!(super::size(123_456), "0.12 MB");
        assert_eq!(super::size(12_000_000), "12 MB");
        assert_eq!(super::size(412_600_000), "412.6 MB");
        assert_eq!(super::size(3_100_000_000), "3.1 GB");
    }

    #[test]
    fn help_glyphs_are_one_code_point_two_columns_wide_and_distinct() {
        let glyphs: std::collections::BTreeSet<char> =
            super::HELP_GLYPHS.iter().map(|(_, glyph)| *glyph).collect();
        assert_eq!(glyphs.len(), super::HELP_GLYPHS.len());
        for glyph in glyphs {
            assert_eq!(glyph.width(), Some(2), "{glyph}");
            assert!(
                Glyph::ALL
                    .iter()
                    .all(|status| *status == Glyph::Library || status.emoji() != glyph.to_string()),
                "{glyph}"
            );
        }
    }

    #[test]
    fn counts_group_thousands() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(18_234), "18,234");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
}

#[cfg(test)]
mod status_terminal_tests {
    use std::io;
    use std::sync::{Arc, Mutex, PoisonError};

    use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, TermLike};
    use unicode_width::UnicodeWidthChar as _;

    use super::{
        Output, OutputStyle, StatusTerminal, finished_style, running_style, status_target_on,
    };

    /// A screen of cells that wraps at its own width, as a terminal does, while telling
    /// indicatif the width it `reports`.
    #[derive(Debug, Clone)]
    struct Screen {
        reports: u16,
        state: Arc<Mutex<Cells>>,
    }

    #[derive(Debug, Default)]
    struct Cells {
        width: usize,
        /// Wraps as soon as the last column is filled, not at the next glyph.
        eager: bool,
        rows: Vec<Vec<char>>,
        row: usize,
        column: usize,
    }

    impl Cells {
        fn cell_row(&mut self) -> &mut Vec<char> {
            if self.rows.len() <= self.row {
                self.rows.resize(self.row + 1, Vec::new());
            }
            &mut self.rows[self.row]
        }

        fn put(&mut self, glyph: char) {
            let width = glyph.width().unwrap_or(0);
            if width == 0 {
                return;
            }
            if self.column + width > self.width {
                self.row += 1;
                self.column = 0;
            }
            let column = self.column;
            let row = self.cell_row();
            if row.len() < column + width {
                row.resize(column + width, ' ');
            }
            row[column] = glyph;
            if width == 2 {
                row[column + 1] = '\0';
            }
            self.column += width;
            if self.eager && self.column >= self.width {
                self.row += 1;
                self.column = 0;
            }
        }
    }

    impl Screen {
        fn new(width: usize, reports: u16, eager: bool) -> Self {
            Self {
                reports,
                state: Arc::new(Mutex::new(Cells {
                    width,
                    eager,
                    ..Cells::default()
                })),
            }
        }

        fn cells(&self) -> std::sync::MutexGuard<'_, Cells> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// The visible rows, trailing blanks dropped.
        fn lines(&self) -> Vec<String> {
            let mut lines: Vec<String> = self
                .cells()
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .filter(|cell| **cell != '\0')
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect();
            while lines.last().is_some_and(String::is_empty) {
                lines.pop();
            }
            lines
        }
    }

    impl TermLike for Screen {
        fn width(&self) -> u16 {
            self.reports
        }

        fn move_cursor_up(&self, n: usize) -> io::Result<()> {
            let mut cells = self.cells();
            cells.row = cells.row.saturating_sub(n);
            Ok(())
        }

        fn move_cursor_down(&self, n: usize) -> io::Result<()> {
            self.cells().row += n;
            Ok(())
        }

        fn move_cursor_right(&self, n: usize) -> io::Result<()> {
            self.cells().column += n;
            Ok(())
        }

        fn move_cursor_left(&self, n: usize) -> io::Result<()> {
            let mut cells = self.cells();
            cells.column = cells.column.saturating_sub(n);
            Ok(())
        }

        fn write_line(&self, s: &str) -> io::Result<()> {
            self.write_str(s)?;
            self.write_str("\n")
        }

        fn write_str(&self, s: &str) -> io::Result<()> {
            let mut cells = self.cells();
            let mut rest = s;
            while let Some(glyph) = rest.chars().next() {
                if let Some(after) = rest.strip_prefix("\x1b[K") {
                    let column = cells.column;
                    cells.cell_row().truncate(column);
                    rest = after;
                    continue;
                }
                match glyph {
                    '\n' => {
                        cells.row += 1;
                        cells.column = 0;
                    }
                    '\r' => cells.column = 0,
                    glyph => cells.put(glyph),
                }
                rest = &rest[glyph.len_utf8()..];
            }
            Ok(())
        }

        fn clear_line(&self) -> io::Result<()> {
            let mut cells = self.cells();
            cells.cell_row().clear();
            cells.column = 0;
            Ok(())
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Draws three status lines through every phase of a sync on `screen` and answers the
    /// rows shown after each frame.
    fn frames_on(screen: &Screen) -> Vec<Vec<String>> {
        let block = MultiProgress::with_draw_target(ProgressDrawTarget::term_like(Box::new(
            StatusTerminal::new(screen.clone()),
        )));
        let bars: Vec<ProgressBar> = [
            "📦 source  preparing...",
            "📦 docs    waiting...",
            "🔍 history analyzing...",
        ]
        .into_iter()
        .map(|message| {
            block.add(
                ProgressBar::new_spinner()
                    .with_style(running_style().tick_strings(&["*", "+", "-"]))
                    .with_message(message),
            )
        })
        .collect();
        let mut frames = Vec::new();
        let mut draw = |bar: &ProgressBar| {
            bar.force_draw();
            frames.push(screen.lines());
        };
        for tick in 0..4 {
            bars[0].set_message(format!("📦 source  writing...  {tick} symbols"));
            bars[0].tick();
            draw(&bars[0]);
        }
        bars[1].set_style(finished_style());
        bars[1].finish_with_message("📦 docs    written  12 pages");
        draw(&bars[0]);
        for tick in 0..3 {
            bars[0].set_message(format!(
                "📦 source  writing...  {tick} symbols, a message long enough to pass the width"
            ));
            bars[0].tick();
            draw(&bars[0]);
        }
        bars[0].set_style(finished_style());
        bars[0].finish_with_message("📦 source  indexed  3 symbols");
        bars[2].set_style(finished_style());
        bars[2].finish_with_message("🔍 history analyzed  9 Git revisions");
        draw(&bars[2]);
        frames
    }

    /// Update and server start hand their first row to their running stage.
    #[test]
    fn command_progress_replaces_the_start_row() {
        use crate::{
            CliCommand,
            server::{AuthMode, ServerCommand},
        };

        for command in [
            CliCommand::Update,
            CliCommand::Server {
                command: ServerCommand::Start {
                    foreground: false,
                    auth: AuthMode::Token,
                    replacement: false,
                    startup_report: false,
                },
            },
        ] {
            for (width, eager) in [(120, false), (40, false), (40, true)] {
                let screen = Screen::new(usize::from(width), width, eager);
                let output = Output {
                    stderr: OutputStyle {
                        redraw: true,
                        width: Some(usize::from(width)),
                        ..OutputStyle::plain()
                    },
                    ..Output::plain()
                };
                let line = command
                    .start_line()
                    .expect("the command prints a start line");
                let message = line.render(output.stderr);
                screen
                    .write_line(&output.start_text(&line))
                    .expect("start line written");
                assert_eq!(screen.lines().len(), 1, "{:?}", screen.lines());
                let bar =
                    ProgressBar::with_draw_target(None, status_target_on(screen.clone(), true))
                        .with_style(running_style().tick_strings(&["*", "+"]))
                        .with_message(message.clone());
                for _ in 0..3 {
                    bar.tick();
                    bar.force_draw();
                    assert_eq!(screen.lines().len(), 1, "{:?}", screen.lines());
                    if width == 120 {
                        assert!(
                            screen.lines()[0].ends_with(&message),
                            "{:?}",
                            screen.lines()
                        );
                    }
                }
                bar.set_style(finished_style());
                bar.finish_with_message("finished");
                bar.force_draw();
                assert_eq!(screen.lines(), ["finished"]);
            }
        }
    }

    #[test]
    fn status_lines_redraw_in_place_within_the_width() {
        // The screen as wide as it reports, wrapping late or eagerly, and wider than it
        // reports.
        for screen in [
            Screen::new(40, 40, false),
            Screen::new(40, 40, true),
            Screen::new(64, 40, false),
        ] {
            let frames = frames_on(&screen);
            // A block shows only the bars that have drawn: the docs line first draws when it
            // finishes, the history line at the end.
            assert_eq!(
                frames.iter().map(Vec::len).collect::<Vec<_>>(),
                [1, 1, 1, 1, 2, 2, 2, 2, 3],
                "{frames:#?}"
            );
            for frame in &frames {
                for line in frame {
                    assert!(
                        unicode_width::UnicodeWidthStr::width(line.as_str()) < 40,
                        "{line:?}"
                    );
                }
            }
            assert_eq!(
                frames.last().map(Vec::as_slice),
                Some(
                    [
                        "📦 source  indexed  3 symbols".to_owned(),
                        "📦 docs    written  12 pages".to_owned(),
                        "🔍 history analyzed  9 Git revisions".to_owned(),
                    ]
                    .as_slice()
                )
            );
            // The tick before the first draw advanced the spinner.
            assert!(frames[0][0].starts_with("+ 📦 source"), "{:?}", frames[0]);
        }
    }
    #[test]
    fn a_dropped_block_ends_its_last_line() {
        let screen = Screen::new(40, 40, false);
        {
            let block = MultiProgress::with_draw_target(ProgressDrawTarget::term_like(Box::new(
                StatusTerminal::new(screen.clone()),
            )));
            let bars: Vec<ProgressBar> = ["📦 source  writing...", "🔍 history analyzing..."]
                .into_iter()
                .map(|message| {
                    block.add(
                        ProgressBar::new_spinner()
                            .with_style(running_style().tick_strings(&["*", "+"]))
                            .with_message(message),
                    )
                })
                .collect();
            for bar in &bars {
                bar.force_draw();
            }
            for bar in &bars {
                bar.set_style(finished_style());
                bar.finish();
            }
            // Dropped as a sync drops its block, with no line break written after it.
            drop((block, bars));
        }
        screen.write_str("error: the sync failed").expect("written");
        // The finished lines stay; the next text starts on a row of its own.
        let lines = screen.lines();
        assert_eq!(lines.len(), 3, "{lines:#?}");
        assert!(lines[0].ends_with("📦 source  writing..."), "{lines:#?}");
        assert!(lines[1].ends_with("🔍 history analyzing..."), "{lines:#?}");
        assert_eq!(lines[2], "error: the sync failed");
    }
}

#[cfg(test)]
mod held_records_tests {
    use std::io::{self, Write as _};
    use std::sync::{Arc, Mutex, PoisonError};

    use super::{
        BlockRecords, HeldRecords, Output, RecordStderr, begin_status_block, end_status_block,
    };

    /// A sink the test reads back.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Sink {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned()
        }
    }

    impl io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Writes one `warn` record from a target outside the sync through the record writer.
    fn warn_from_elsewhere() {
        let (recorder, _drain) = rift_tracing::ScopedRecorder::builder()
            .stderr_writer(RecordStderr::new)
            .install()
            .expect("recorder");
        rift_tracing::warn!(target: "rift_mcp::other", "an unrelated warning");
        drop(recorder);
    }

    /// A record written while the sync's lines show is held, then printed once after those
    /// lines when the guard drops.
    #[test]
    fn a_held_record_prints_once_after_the_block_when_the_guard_drops() {
        let sink = Sink::default();
        let mut guard = HeldRecords {
            output: Output::plain(),
            sink: sink.clone(),
        };
        begin_status_block(None, BlockRecords::Hold);
        warn_from_elsewhere();
        assert_eq!(sink.text(), "", "the record waits while the block shows");
        guard.sink.write_all(b"stage line\n").expect("sink");
        end_status_block();
        drop(guard);
        let text = sink.text();
        assert_eq!(text.matches("an unrelated warning").count(), 1, "{text}");
        assert!(text.starts_with("stage line\n"), "{text}");
        assert!(text.contains("WARN"), "{text}");
    }

    /// The guard prints the held records when a panic unwinds through it.
    #[test]
    fn a_held_record_prints_when_a_panic_unwinds_through_the_guard() {
        let sink = Sink::default();
        let held = sink.clone();
        let unwound = std::panic::catch_unwind(move || {
            let _guard = HeldRecords {
                output: Output::plain(),
                sink: held,
            };
            begin_status_block(None, BlockRecords::Hold);
            warn_from_elsewhere();
            end_status_block();
            panic!("the command failed");
        });
        assert!(unwound.is_err());
        let text = sink.text();
        assert_eq!(text.matches("an unrelated warning").count(), 1, "{text}");
    }
}
