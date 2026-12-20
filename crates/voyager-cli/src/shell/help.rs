//! Width-aware rendering for the shell `:help` command.

use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use crate::output::{OutputWriter, StyleRole};

use super::{META_COMMANDS, MetaCommand, MetaGroup, meta_command};

const INDENT: usize = 2;
const GAP: usize = 2;
const MAX_KEY_WIDTH: usize = 28;
const NARROW_WIDTH: usize = 60;

const EDITING_KEYS: &[(&str, &str)] = &[
    (
        "Enter / ;",
        "Submit a meta-command or a complete statement (a line ending with `;` outside strings and comments). On a query line Enter accepts the highlighted entry when the explicit Tab completion menu is open and otherwise closes an automatic suggestion menu and submits or continues the statement. On a meta line the menu highlight always shows what Enter does: an argument menu for a command valid without an argument draws no selected item until Tab or an arrow key moves the highlight, so Enter on the empty argument submits the command and shows its state, while a command that requires an argument highlights its first suggestion and Enter accepts it (press Enter again to run it); an exact argument match submits as typed, and a partial argument accepts the highlighted match. Accepting a meta-command that takes arguments opens its argument suggestions immediately.",
    ),
    (
        "...",
        "Keep an unfinished statement open in one multiline buffer with a `...` continuation prompt.",
    ),
    (
        "Up / Down",
        "Move between the lines of an unfinished statement (earlier lines stay editable) and recall history only from its first or last line.",
    ),
    (
        "Tab",
        "Open or cycle the completion menu and accept a sole match; typing never auto-inserts one. On a query line with the automatic `:`/`$` suggestion menu showing, Tab switches to the explicit Tab completion menu. Accepting a meta-command that takes arguments, including Tab on its exact name, also opens its argument suggestions immediately. A query-context menu closes when a typed character cannot continue the current token.",
    ),
    (
        "Backspace / Delete",
        "Keep the meta-command menu open and re-filter it while the line is still a meta-command or argument prefix; after a deletion the dimmed inline hint stays suppressed until the line grows again.",
    ),
    (
        "Right / End",
        "Accept the dimmed inline hint and move the cursor right; the meta-command menu follows the buffer.",
    ),
    ("Esc", "Close the completion menu until the next edit."),
    ("Ctrl-R", "Search history."),
    (
        "Ctrl-C",
        "Cancel a running query, or clear the whole current input (closing and clearing any open completion menu first).",
    ),
    (
        "Ctrl-D",
        "Exit on an empty prompt; with text remaining, delete the character under the cursor. Because an unfinished statement stays in the editor, press Ctrl-C to discard it, then Ctrl-D.",
    ),
    (
        "Paste",
        "With bracketed paste (TERM set and not dumb), multiline paste is inserted as text and runs only when submitted; otherwise a pasted newline is submitted as Enter. Copy and paste use the terminal's own shortcuts. Bracketed paste and click-to-cursor markers are emitted only when TERM is set and not dumb.",
    ),
];

/// Renders the grouped meta-command overview and the editing key list for `width` columns.
pub(super) fn render_help(out: &OutputWriter, width: usize) -> String {
    let width = width.max(5);
    let mut lines = Vec::new();
    push_heading(out, "Meta-commands:", width, &mut lines);
    for group in MetaGroup::ALL {
        let entries = META_COMMANDS
            .iter()
            .filter(|command| command.group == group)
            .map(|command| (command.usage.to_string(), command.description.to_string()))
            .collect::<Vec<_>>();
        if entries.is_empty() {
            continue;
        }
        lines.push(String::new());
        push_heading(out, group.heading(), width, &mut lines);
        push_entries(out, &entries, width, &mut lines);
    }
    lines.push(String::new());
    push_heading(out, "Editing", width, &mut lines);
    let editing = EDITING_KEYS
        .iter()
        .map(|(key, description)| ((*key).to_string(), (*description).to_string()))
        .collect::<Vec<_>>();
    push_entries(out, &editing, width, &mut lines);
    finish(lines)
}

/// Renders the usage, description and arguments for one meta-command.
pub(super) fn render_command_help(
    out: &OutputWriter,
    width: usize,
    target: &str,
) -> Result<String, String> {
    let normalized = normalize_help_target(target);
    let Some(command) = meta_command(&normalized) else {
        return Err(format!(
            "unknown meta-command `{normalized}`; type :help for the list"
        ));
    };
    let width = width.max(5);
    let mut lines = Vec::new();
    push_heading(out, "Meta-command:", width, &mut lines);
    let entries = command_entries(command);
    push_entries(out, &entries, width, &mut lines);
    Ok(finish(lines))
}

fn command_entries(command: &MetaCommand) -> Vec<(String, String)> {
    let mut entries = vec![
        (command.usage.to_string(), command.description.to_string()),
        ("Arguments".to_string(), command.arguments.to_string()),
    ];
    if !command.aliases.is_empty() {
        entries.push(("Alias".to_string(), command.aliases.join(", ")));
    }
    entries
}

fn normalize_help_target(target: &str) -> String {
    let trimmed = target.trim();
    if trimmed.starts_with(':') {
        trimmed.to_string()
    } else {
        format!(":{trimmed}")
    }
}

fn finish(lines: Vec<String>) -> String {
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn push_heading(out: &OutputWriter, heading: &str, width: usize, lines: &mut Vec<String>) {
    for chunk in wrap_text(heading, width) {
        lines.push(out.style_stdout(StyleRole::Heading, &chunk));
    }
}

fn push_entries(
    out: &OutputWriter,
    entries: &[(String, String)],
    width: usize,
    lines: &mut Vec<String>,
) {
    if entries.is_empty() {
        return;
    }
    let max_key = entries
        .iter()
        .map(|(key, _)| key.width())
        .max()
        .unwrap_or(0);
    if width < NARROW_WIDTH {
        let key_indent = INDENT.min(width.saturating_sub(1));
        let desc_indent = (key_indent + 2).min(width.saturating_sub(1));
        for (key, description) in entries {
            push_wrapped_styled(out, StyleRole::Key, key, key_indent, width, lines);
            push_wrapped_plain(description, desc_indent, width, lines);
        }
        return;
    }
    let key_col = max_key.min(MAX_KEY_WIDTH);
    let desc_indent = INDENT + key_col + GAP;
    let desc_width = width.saturating_sub(desc_indent).max(1);
    for (key, description) in entries {
        let key_width = key.width();
        let description_lines = wrap_text(description, desc_width);
        if key_width <= key_col {
            let styled_key = out.style_stdout(StyleRole::Key, key);
            let padding = " ".repeat(key_col - key_width + GAP);
            let first = description_lines.first().map(String::as_str).unwrap_or("");
            if first.is_empty() {
                lines.push(format!("{}{styled_key}", " ".repeat(INDENT)));
            } else {
                lines.push(format!(
                    "{}{styled_key}{padding}{first}",
                    " ".repeat(INDENT)
                ));
            }
            for line in description_lines.iter().skip(1) {
                lines.push(format!("{}{line}", " ".repeat(desc_indent)));
            }
        } else {
            push_wrapped_styled(out, StyleRole::Key, key, INDENT, width, lines);
            for line in description_lines {
                lines.push(format!("{}{line}", " ".repeat(desc_indent)));
            }
        }
    }
}

fn push_wrapped_styled(
    out: &OutputWriter,
    role: StyleRole,
    text: &str,
    indent: usize,
    width: usize,
    lines: &mut Vec<String>,
) {
    let available = width.saturating_sub(indent).max(1);
    for chunk in wrap_text(text, available) {
        lines.push(format!(
            "{}{}",
            " ".repeat(indent),
            out.style_stdout(role, &chunk)
        ));
    }
}

fn push_wrapped_plain(text: &str, indent: usize, width: usize, lines: &mut Vec<String>) {
    let available = width.saturating_sub(indent).max(1);
    for chunk in wrap_text(text, available) {
        lines.push(format!("{}{chunk}", " ".repeat(indent)));
    }
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for word in text.split_whitespace() {
        let word_width = word.width();
        if word_width <= width {
            if current.is_empty() {
                current.push_str(word);
                current_width = word_width;
            } else if current_width + 1 + word_width <= width {
                current.push(' ');
                current.push_str(word);
                current_width += 1 + word_width;
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
                current_width = word_width;
            }
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        let mut chunk = String::new();
        let mut chunk_width = 0usize;
        for ch in word.chars() {
            let ch_width = ch.width().unwrap_or(0);
            if chunk_width + ch_width > width && !chunk.is_empty() {
                lines.push(std::mem::take(&mut chunk));
                chunk_width = 0;
            }
            chunk.push(ch);
            chunk_width += ch_width;
        }
        if !chunk.is_empty() {
            current = chunk;
            current_width = chunk_width;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}
