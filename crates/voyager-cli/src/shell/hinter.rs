//! History hinter that suppresses hints after a deletion.

use std::sync::{Arc, Mutex};

use nu_ansi_term::Style;
use reedline::{DefaultHinter, Hinter, History};

/// State shared with the completion menu so it can tell whether the inline meta
/// hint is currently visible or suppressed after a deletion.
#[derive(Debug, Default)]
pub(super) struct MetaHintState {
    pub(super) line: String,
    pub(super) suppressed: bool,
}

/// Wraps [`DefaultHinter`] so a history hint is not redrawn right after text
/// is removed. Suppression lasts until the line grows again; moving the cursor
/// keeps it suppressed. Meta-command inline hints share the same state machine.
pub(super) struct HistoryHinter {
    inner: DefaultHinter,
    previous_line: String,
    suppressed: bool,
    meta_hint: String,
    state: Option<Arc<Mutex<MetaHintState>>>,
}

impl HistoryHinter {
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::with_state(None)
    }

    pub(super) fn with_state(state: Option<Arc<Mutex<MetaHintState>>>) -> Self {
        Self {
            inner: DefaultHinter::default()
                .with_min_chars(2)
                .with_style(Style::new().dimmed()),
            previous_line: String::new(),
            suppressed: false,
            meta_hint: String::new(),
            state,
        }
    }

    fn publish(&self, line: &str) {
        if let Some(state) = &self.state {
            let mut state = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.line.clear();
            state.line.push_str(line);
            state.suppressed = self.suppressed;
        }
    }
}

impl Hinter for HistoryHinter {
    fn handle(
        &mut self,
        line: &str,
        pos: usize,
        history: &dyn History,
        use_ansi_coloring: bool,
        cwd: &str,
    ) -> String {
        let current_len = line.chars().count();
        let previous_len = self.previous_line.chars().count();
        if current_len < previous_len {
            self.suppressed = true;
        } else if current_len > previous_len {
            self.suppressed = false;
        }
        self.previous_line.clear();
        self.previous_line.push_str(line);
        let result = if line.trim_start().starts_with(':') {
            let meta_hint = if self.suppressed || pos < line.len() || line.contains('\n') {
                String::new()
            } else {
                super::meta_command_hint(line).unwrap_or_default()
            };
            if !meta_hint.is_empty() {
                let _ = self.inner.handle("", pos, history, use_ansi_coloring, cwd);
                self.meta_hint = meta_hint;
                if use_ansi_coloring {
                    Style::new().dimmed().paint(&self.meta_hint).to_string()
                } else {
                    self.meta_hint.clone()
                }
            } else {
                self.meta_hint.clear();
                if self.suppressed || pos < line.len() || line.contains('\n') {
                    let _ = self.inner.handle("", pos, history, use_ansi_coloring, cwd);
                    String::new()
                } else {
                    self.inner
                        .handle(line, pos, history, use_ansi_coloring, cwd)
                }
            }
        } else {
            self.meta_hint.clear();
            if self.suppressed {
                let _ = self.inner.handle("", pos, history, use_ansi_coloring, cwd);
                String::new()
            } else {
                self.inner
                    .handle(line, pos, history, use_ansi_coloring, cwd)
            }
        };
        self.publish(line);
        result
    }

    fn complete_hint(&self) -> String {
        if self.suppressed {
            String::new()
        } else if !self.meta_hint.is_empty() {
            self.meta_hint.clone()
        } else {
            self.inner.complete_hint()
        }
    }

    fn next_hint_token(&self) -> String {
        if self.suppressed {
            String::new()
        } else if !self.meta_hint.is_empty() {
            self.meta_hint.clone()
        } else {
            self.inner.next_hint_token()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reedline::{FileBackedHistory, HistoryItem};

    fn history_with(entry: &str) -> FileBackedHistory {
        let mut history = FileBackedHistory::new(10).expect("in-memory history");
        history
            .save(HistoryItem::from_command_line(entry))
            .expect("save history item");
        history
    }

    fn handle(
        hinter: &mut HistoryHinter,
        line: &str,
        pos: usize,
        history: &FileBackedHistory,
    ) -> String {
        hinter.handle(line, pos, history, true, "")
    }

    #[test]
    fn typing_forward_keeps_hint_text_style_and_completion() {
        let history = history_with("RETURN 12345;");
        let mut hinter = HistoryHinter::new();

        let token_hint = handle(&mut hinter, "RET", 3, &history);
        assert_eq!(
            token_hint,
            Style::new().dimmed().paint("URN 12345;").to_string()
        );
        assert_eq!(hinter.complete_hint(), "URN 12345;");
        assert_eq!(hinter.next_hint_token(), "URN");

        let hint = handle(&mut hinter, "RETURN 1234", 11, &history);
        assert_eq!(
            hint,
            Style::new().dimmed().paint("5;").to_string(),
            "forward hint text or style changed"
        );
        assert_eq!(hinter.complete_hint(), "5;");
        assert_eq!(hinter.next_hint_token(), "5");
        assert_eq!(
            hinter.handle("RETURN 1234", 11, &history, false, ""),
            "5;",
            "uncoloured forward hint changed"
        );
    }

    #[test]
    fn delete_suppresses_until_the_line_grows_again() {
        let history = history_with("RETURN 12345;");
        let mut hinter = HistoryHinter::new();

        assert_eq!(
            handle(&mut hinter, "RETURN 12345", 12, &history),
            "\x1b[2m;\x1b[0m"
        );

        // Backspace removes the `5`: no hint, and completion is empty while suppressed.
        assert_eq!(handle(&mut hinter, "RETURN 1234", 11, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");

        // Cursor movement alone keeps hints suppressed.
        assert_eq!(handle(&mut hinter, "RETURN 1234", 0, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");

        // Typing again grows the line and brings the hint back.
        assert_eq!(
            handle(&mut hinter, "RETURN 12345", 12, &history),
            "\x1b[2m;\x1b[0m"
        );
        assert_eq!(hinter.complete_hint(), ";");
        assert_eq!(hinter.next_hint_token(), ";");
    }

    #[test]
    fn same_length_change_after_delete_stays_suppressed() {
        let mut history = history_with("RETURN 12345;");
        history
            .save(HistoryItem::from_command_line("RETURN 12399;"))
            .expect("save second history item");
        let mut hinter = HistoryHinter::new();

        assert_eq!(
            handle(&mut hinter, "RETURN 12345", 12, &history),
            "\x1b[2m;\x1b[0m"
        );
        assert_eq!(handle(&mut hinter, "RETURN 1234", 11, &history), "");
        assert_eq!(handle(&mut hinter, "RETURN 1239", 11, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");
        assert_eq!(
            handle(&mut hinter, "RETURN 12399", 12, &history),
            "\x1b[2m;\x1b[0m"
        );
    }

    #[test]
    fn fresh_prompt_shows_hints_again_when_typing() {
        let history = history_with("RETURN 12345;");
        let mut hinter = HistoryHinter::new();

        assert_eq!(
            handle(&mut hinter, "RETURN 12345", 12, &history),
            "\x1b[2m;\x1b[0m"
        );
        // Submitting clears the editor buffer to an empty line.
        assert_eq!(handle(&mut hinter, "", 0, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(
            handle(&mut hinter, "RET", 3, &history),
            Style::new().dimmed().paint("URN 12345;").to_string()
        );
    }

    #[test]
    fn middle_edit_that_shortens_the_line_suppresses_history_hints() {
        let history = history_with("RETURN 1111;");
        let mut hinter = HistoryHinter::new();

        assert_eq!(
            handle(&mut hinter, "RETURN 1111", 11, &history),
            "\x1b[2m;\x1b[0m"
        );
        // Delete one character in the middle of the line; the shorter text is
        // still a history prefix, so only suppression keeps the hint hidden.
        assert_eq!(handle(&mut hinter, "RETURN 111", 8, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");
        assert_eq!(
            handle(&mut hinter, "RETURN 1111", 11, &history),
            "\x1b[2m;\x1b[0m"
        );
    }

    #[test]
    fn meta_hint_is_dimmed_and_accepted_as_one_hint() {
        let history = history_with("RETURN 12345;");
        let mut hinter = HistoryHinter::new();

        let hint = handle(&mut hinter, ":he", 3, &history);
        assert_eq!(hint, "\x1b[2mlp\x1b[0m");
        assert_eq!(hinter.complete_hint(), "lp");
        assert_eq!(hinter.next_hint_token(), "lp");
        assert_eq!(handle(&mut hinter, ":he", 3, &history), "\x1b[2mlp\x1b[0m");
        // Colour disabled returns the plain remainder.
        let mut plain = HistoryHinter::new();
        assert_eq!(plain.handle(":he", 3, &history, false, ""), "lp");
        // Exact and wrong-case prefixes have no hint, and history hints do not
        // leak onto meta lines.
        assert_eq!(handle(&mut hinter, ":help", 5, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(handle(&mut hinter, ":HE", 3, &history), "");
        assert_eq!(hinter.complete_hint(), "");
    }

    #[test]
    fn meta_line_without_meta_hint_falls_back_to_history_hint() {
        let history = history_with(":format json");
        let mut hinter = HistoryHinter::new();

        let hint = handle(&mut hinter, ":format ", 8, &history);
        assert_eq!(hint, Style::new().dimmed().paint("json").to_string());
        assert_eq!(hinter.complete_hint(), "json");
        assert_eq!(hinter.next_hint_token(), "json");

        // Deletion suppression applies to the history fallback too.
        assert_eq!(handle(&mut hinter, ":format", 7, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");
        assert_eq!(
            handle(&mut hinter, ":format ", 8, &history),
            Style::new().dimmed().paint("json").to_string()
        );
        assert_eq!(hinter.complete_hint(), "json");
        assert_eq!(hinter.next_hint_token(), "json");
    }

    #[test]
    fn deleting_a_meta_command_suppresses_its_hint_until_growth() {
        let history = history_with("RETURN 12345;");
        let mut hinter = HistoryHinter::new();

        assert_eq!(handle(&mut hinter, ":h", 2, &history), "\x1b[2melp\x1b[0m");
        assert_eq!(handle(&mut hinter, ":he", 3, &history), "\x1b[2mlp\x1b[0m");
        assert_eq!(handle(&mut hinter, ":h", 2, &history), "");
        assert_eq!(hinter.complete_hint(), "");
        assert_eq!(hinter.next_hint_token(), "");
        assert_eq!(handle(&mut hinter, ":he", 3, &history), "\x1b[2mlp\x1b[0m");
        assert_eq!(hinter.complete_hint(), "lp");
    }
}
