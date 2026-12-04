//! Problems found in a configuration, pointing into the files they come
//! from. Front ends render them (the CLI with ariadne); nothing here knows
//! about terminals.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    /// The first label is where the problem is; the others add context.
    pub labels: Vec<Label>,
    pub notes: Vec<String>,
    pub help: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Label {
    pub file: PathBuf,
    /// Byte range in the file's text.
    pub span: Range<usize>,
    pub message: String,
}

impl Diagnostic {
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(Severity::Error, message)
    }

    pub fn warning(message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, message)
    }

    fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            labels: Vec::new(),
            notes: Vec::new(),
            help: Vec::new(),
        }
    }

    pub fn with_label(mut self, file: &Path, span: Range<usize>, message: impl Into<String>) -> Self {
        self.labels.push(Label {
            file: file.to_owned(),
            span,
            message: message.into(),
        });
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help.push(help.into());
        self
    }
}

/// Diagnostics together with the text of the files their labels point into,
/// as it was when they were made (lnix restores files after a failed build).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub diagnostics: Vec<Diagnostic>,
    pub sources: BTreeMap<PathBuf, String>,
}

impl Report {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn single(diagnostic: Diagnostic, sources: impl IntoIterator<Item = (PathBuf, String)>) -> Self {
        let mut report = Self::new();
        report.sources.extend(sources);
        report.push(diagnostic);
        report
    }

    pub fn push(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }

    pub fn add_source(&mut self, path: &Path, text: String) {
        self.sources.entry(path.to_owned()).or_insert(text);
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.severity == Severity::Error)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let first = self
            .diagnostics
            .iter()
            .find(|d| d.severity == Severity::Error)
            .or(self.diagnostics.first());
        match first {
            Some(diagnostic) => f.write_str(&diagnostic.message),
            None => f.write_str("no problems"),
        }
    }
}

impl std::error::Error for Report {}

/// A TOML syntax error in `file`.
pub fn toml_syntax(file: &Path, text: &str, error: &toml_edit::TomlError) -> Report {
    let message = error.message().trim_end();
    let diagnostic = Diagnostic::error(format!("{} is not valid TOML", display_name(file)));
    let diagnostic = match error.span() {
        Some(span) => diagnostic.with_label(file, widen(text, span), message),
        None => diagnostic.with_note(message),
    };
    Report::single(diagnostic, [(file.to_owned(), text.to_owned())])
}

/// An empty span points at the character there, if any, so that it shows.
pub fn widen(text: &str, span: Range<usize>) -> Range<usize> {
    if !span.is_empty() {
        return span;
    }
    let start = span.start.min(text.len());
    let end = text[start..].chars().next().map_or(start, |c| start + c.len_utf8());
    start..end
}

/// The file name, for messages that otherwise show a full path.
pub fn display_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Byte offset of a 1-based line and column (columns count characters).
pub fn offset_of(text: &str, line: usize, column: usize) -> Option<usize> {
    let start = if line <= 1 {
        0
    } else {
        text.match_indices('\n').nth(line - 2)?.0 + 1
    };
    let line_text = text[start..].split('\n').next().unwrap_or("");
    let within = line_text
        .char_indices()
        .nth(column.saturating_sub(1))
        .map_or(line_text.len(), |(i, _)| i);
    Some(start + within)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_count_characters() {
        let text = "a = 1\n# 日本語\nb = 2\n";
        assert_eq!(offset_of(text, 1, 1), Some(0));
        assert_eq!(offset_of(text, 2, 3), Some(8));
        assert_eq!(&text[offset_of(text, 2, 4).unwrap()..][..3], "本");
        assert_eq!(offset_of(text, 3, 1), Some(text.find('b').unwrap()));
        assert_eq!(offset_of(text, 9, 1), None);
    }

    #[test]
    fn syntax_errors_point_at_the_problem() {
        let text = "[a]\nb = \n";
        let error = text.parse::<toml_edit::DocumentMut>().unwrap_err();
        let report = toml_syntax(Path::new("/etc/nixos/lightnix.toml"), text, &error);
        let diagnostic = &report.diagnostics[0];
        assert_eq!(diagnostic.message, "lightnix.toml is not valid TOML");
        let span = diagnostic.labels[0].span.clone();
        assert!(span.start >= 8 && !span.is_empty(), "{span:?}");
        assert!(report.sources.contains_key(Path::new("/etc/nixos/lightnix.toml")));
    }
}
