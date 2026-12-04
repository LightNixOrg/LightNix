//! Printing diagnostics and errors: to the terminal, or as JSON lines for
//! editors and other programs (`--message-format json`).

use std::fmt;
use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::sync::OnceLock;

use ariadne::{Color, Config, Fmt as _, IndexType, Label, ReportKind};
use light_nix::system::{ApplyError, SystemError};
use light_nix_core::diagnostic::{Diagnostic, Report, Severity};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum MessageFormat {
    Human,
    Json,
}

static FORMAT: OnceLock<MessageFormat> = OnceLock::new();

pub fn set_format(format: MessageFormat) {
    let _ = FORMAT.set(format);
}

pub fn json() -> bool {
    FORMAT.get() == Some(&MessageFormat::Json)
}

/// `println!` for progress and plans; on stderr when stdout carries JSON.
macro_rules! say {
    ($($arg:tt)*) => {
        if $crate::render::json() {
            eprintln!($($arg)*)
        } else {
            println!($($arg)*)
        }
    };
}

/// A context line for an error that is printed after it, such as "the file
/// was restored".
#[derive(Debug)]
pub struct Afterword(pub String);

impl fmt::Display for Afterword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn color() -> bool {
    std::io::stderr().is_terminal() && no_color_unset()
}

/// Whether to color what goes to stdout (results, not diagnostics).
pub fn stdout_color() -> bool {
    std::io::stdout().is_terminal() && no_color_unset()
}

fn no_color_unset() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

pub fn report(report: &Report) {
    if json() {
        for diagnostic in &report.diagnostics {
            print_json(diagnostic, report);
        }
        return;
    }
    let color = color();
    for (i, diagnostic) in report.diagnostics.iter().enumerate() {
        if i > 0 {
            eprintln!();
        }
        print(diagnostic, report, color);
    }
    let errors = report.diagnostics.iter().filter(|d| d.severity == Severity::Error).count();
    if errors > 1 {
        eprintln!("\n{}", paint(&format!("{errors} errors"), Color::Red, color));
    }
}

pub fn error(error: &anyhow::Error) {
    let color = color();
    let afterword = error.downcast_ref::<Afterword>();
    let mut chain = error.chain().skip(usize::from(afterword.is_some()));
    if let Some(found) = chain.clone().find_map(as_report) {
        report(found);
    } else if json() {
        if let Some(first) = chain.next() {
            let mut diagnostic = Diagnostic::error(first.to_string());
            diagnostic.notes = chain.map(|cause| format!("caused by: {cause}")).collect();
            print_json(&diagnostic, &Report::new());
        }
    } else if let Some(first) = chain.next() {
        plain(&Diagnostic::error(first.to_string()), color);
        for cause in chain {
            eprintln!("  {} {cause}", paint("Caused by:", Color::Fixed(115), color));
        }
    }
    if let Some(afterword) = afterword {
        eprintln!("{} {afterword}", paint("Note:", Color::Fixed(115), color));
    }
}

fn as_report<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Report> {
    match error.downcast_ref::<SystemError>() {
        Some(SystemError::Diagnosed(report)) => return Some(report),
        Some(_) => return None,
        None => {}
    }
    match error.downcast_ref::<ApplyError>() {
        Some(ApplyError::Rebuild {
            error: SystemError::Diagnosed(report),
            ..
        }) => return Some(report),
        Some(_) => return None,
        None => {}
    }
    error.downcast_ref::<Report>()
}

fn print(diagnostic: &Diagnostic, report: &Report, color: bool) {
    let shown = diagnostic.labels.iter().all(|l| report.sources.contains_key(&l.file));
    let Some(first) = diagnostic.labels.first().filter(|_| shown) else {
        plain(diagnostic, color);
        return;
    };
    let id = |path: &Path| path.display().to_string();
    let (kind, accent) = kind(diagnostic.severity);
    let mut builder = ariadne::Report::build(kind, (id(&first.file), first.span.clone()))
        .with_config(
            Config::default()
                .with_index_type(IndexType::Byte)
                .with_color(color),
        )
        .with_message(&diagnostic.message);
    for (i, label) in diagnostic.labels.iter().enumerate() {
        builder = builder.with_label(
            Label::new((id(&label.file), label.span.clone()))
                .with_message(&label.message)
                .with_color(if i == 0 { accent } else { Color::Blue })
                .with_order(i32::try_from(i).unwrap_or(i32::MAX)),
        );
    }
    for note in &diagnostic.notes {
        builder = builder.with_note(note);
    }
    for help in &diagnostic.help {
        builder = builder.with_help(help);
    }
    let sources = ariadne::sources(report.sources.iter().map(|(path, text)| (id(path), text.as_str())));
    if builder.finish().eprint(sources).is_err() {
        plain(diagnostic, color);
    }
}

/// A diagnostic without source lines, in the style of ariadne's.
fn plain(diagnostic: &Diagnostic, color: bool) {
    let (kind, accent) = kind(diagnostic.severity);
    let title = format!("{kind}:");
    let message = diagnostic.message.replace('\n', &format!("\n{:width$}", "", width = title.len() + 1));
    eprintln!("{} {message}", paint(&title, accent, color));
    let lines = diagnostic
        .notes
        .iter()
        .map(|n| ("Note:", n))
        .chain(diagnostic.help.iter().map(|h| ("Help:", h)));
    for (title, text) in lines {
        let text = text.replace('\n', "\n        ");
        eprintln!("  {} {text}", paint(title, Color::Fixed(115), color));
    }
}

#[derive(Serialize)]
struct JsonDiagnostic<'a> {
    severity: Severity,
    message: &'a str,
    labels: Vec<JsonLabel<'a>>,
    notes: &'a [String],
    help: &'a [String],
}

#[derive(Serialize)]
struct JsonLabel<'a> {
    file: &'a Path,
    message: &'a str,
    start: Position,
    end: Position,
}

/// 1-based line and column (in characters), and the byte offset.
#[derive(Serialize)]
struct Position {
    line: usize,
    column: usize,
    offset: usize,
}

fn position(text: &str, offset: usize) -> Position {
    let offset = offset.min(text.len());
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    Position {
        line: before.matches('\n').count() + 1,
        column: before[line_start..].chars().count() + 1,
        offset,
    }
}

fn print_json(diagnostic: &Diagnostic, report: &Report) {
    let labels = diagnostic
        .labels
        .iter()
        .map(|label| {
            let text = report.sources.get(&label.file).map_or("", String::as_str);
            JsonLabel {
                file: &label.file,
                message: &label.message,
                start: position(text, label.span.start),
                end: position(text, label.span.end),
            }
        })
        .collect();
    let json = JsonDiagnostic {
        severity: diagnostic.severity,
        message: &diagnostic.message,
        labels,
        notes: &diagnostic.notes,
        help: &diagnostic.help,
    };
    // A closed pipe (`| head`) is not worth a panic.
    let _ = writeln!(
        std::io::stdout().lock(),
        "{}",
        serde_json::to_string(&json).expect("diagnostics serialize")
    );
}

fn kind(severity: Severity) -> (ReportKind<'static>, Color) {
    match severity {
        Severity::Error => (ReportKind::Error, Color::Red),
        Severity::Warning => (ReportKind::Warning, Color::Yellow),
    }
}

fn paint(text: &str, color: Color, enabled: bool) -> String {
    if enabled {
        text.fg(color).to_string()
    } else {
        text.to_owned()
    }
}
