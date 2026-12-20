//! History hinter that suppresses hints after a deletion.

use nu_ansi_term::Style;
use reedline::{DefaultHinter, Hinter, History};

/// Wraps [`DefaultHinter`] so a history hint is not redrawn right after text
/// is removed. Suppression lasts until the line grows again; moving the cursor
/// keeps it suppressed.
pub(super) struct HistoryHinter {
    inner: DefaultHinter,
    previous_line: String,
    suppressed: bool,
}

impl HistoryHinter {
    pub(super) fn new() -> Self {
        Self {
            inner: DefaultHinter::default()
                .with_min_chars(2)
                .with_style(Style::new().dimmed()),
            previous_line: String::new(),
            suppressed: false,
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
        if self.suppressed {
            let _ = self.inner.handle("", pos, history, use_ansi_coloring, cwd);
            return String::new();
        }
        self.inner
            .handle(line, pos, history, use_ansi_coloring, cwd)
    }

    fn complete_hint(&self) -> String {
        if self.suppressed {
            String::new()
        } else {
            self.inner.complete_hint()
        }
    }

    fn next_hint_token(&self) -> String {
        if self.suppressed {
            String::new()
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
}
