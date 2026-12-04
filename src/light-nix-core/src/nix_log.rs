//! Reading the log of a Nix command run with `--log-format internal-json`:
//! one `@nix {...}` JSON object per line, among which `msg` entries carry
//! errors and warnings separately from progress output.

use std::path::PathBuf;

use serde::Deserialize;

pub const ERROR: u8 = 0;
pub const WARNING: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Nix verbosity: [`ERROR`], [`WARNING`], or higher for chatter.
    pub level: u8,
    /// The whole message as Nix prints it (with the trace), without colors.
    pub text: String,
    /// The message alone, without colors or the `error:` prefix.
    pub raw: String,
    /// Where an error is, for errors with a position (parse errors,
    /// undefined variables).
    pub position: Option<Position>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Log {
    pub messages: Vec<Message>,
    /// Lines that are not Nix log entries (output of builders and the like).
    pub other: Vec<String>,
}

impl Log {
    pub fn parse(stderr: &str) -> Self {
        let mut log = Self::default();
        for line in stderr.lines() {
            match line.strip_prefix("@nix ") {
                Some(json) => log.messages.extend(message(json)),
                None if !line.trim().is_empty() => log.other.push(strip_ansi(line)),
                None => {}
            }
        }
        log
    }

    /// The error that ended the evaluation.
    pub fn error(&self) -> Option<&Message> {
        self.messages.iter().rev().find(|m| m.level == ERROR && !m.is_trace())
    }

    pub fn warnings(&self) -> impl Iterator<Item = &Message> {
        self.messages
            .iter()
            .filter(|m| m.level == WARNING || (m.level == ERROR && m.is_trace()))
    }
}

impl Message {
    /// `builtins.trace` output, which Nix logs at error level.
    pub fn is_trace(&self) -> bool {
        self.text.starts_with("trace: ")
    }
}

#[derive(Deserialize)]
struct Entry {
    action: String,
    #[serde(default)]
    level: u8,
    #[serde(default)]
    msg: String,
    raw_msg: Option<String>,
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
}

fn message(json: &str) -> Option<Message> {
    let entry: Entry = serde_json::from_str(json).ok()?;
    if entry.action != "msg" {
        return None;
    }
    let text = strip_ansi(&entry.msg);
    let raw = match &entry.raw_msg {
        Some(raw) => strip_ansi(raw),
        None => text.strip_prefix("error: ").unwrap_or(&text).to_owned(),
    };
    let position = match (entry.file, entry.line, entry.column) {
        (Some(file), Some(line), Some(column)) if line > 0 && !file.starts_with('«') => {
            // `file` reads `/path:line:column`.
            let suffix = format!(":{line}:{column}");
            let file = file.strip_suffix(&suffix).unwrap_or(&file);
            Some(Position {
                file: file.into(),
                line,
                column,
            })
        }
        _ => None,
    };
    Some(Message {
        level: entry.level,
        text,
        raw: raw.trim_end().to_owned(),
        position,
    })
}

/// Removes terminal escape sequences (`ESC [ ... letter`).
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_errors_and_warnings() {
        let stderr = concat!(
            r#"@nix {"action":"start","id":1,"level":5,"parent":0,"text":"hashing","type":0}"#,
            "\n",
            r#"@nix {"action":"msg","column":0,"file":"«none»:0","level":1,"line":0,"msg":"\u001b[35;1mevaluation warning:\u001b[0m careful","raw_msg":"careful"}"#,
            "\n",
            "some builder output\n",
            r#"@nix {"action":"msg","column":23,"file":"/etc/nixos/configuration.nix:13:23","level":0,"line":13,"msg":"\u001b[31;1merror:\u001b[0m syntax error","raw_msg":"syntax error, unexpected '='"}"#,
            "\n",
        );
        let log = Log::parse(stderr);
        assert_eq!(log.other, ["some builder output"]);
        let warnings: Vec<_> = log.warnings().map(|m| m.raw.as_str()).collect();
        assert_eq!(warnings, ["careful"]);
        let error = log.error().unwrap();
        assert_eq!(error.text, "error: syntax error");
        assert_eq!(error.raw, "syntax error, unexpected '='");
        assert_eq!(
            error.position,
            Some(Position {
                file: "/etc/nixos/configuration.nix".into(),
                line: 13,
                column: 23
            })
        );
    }

    #[test]
    fn strips_colors() {
        assert_eq!(strip_ansi("\u{1b}[31;1merror:\u{1b}[0m x"), "error: x");
    }
}
