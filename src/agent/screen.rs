use crate::{Flags, TermMode, Terminal};

use super::{Adapter, AgentState, Observation};

pub struct Screen;

// Never walk the transcript looking for a keyword. At most five rows above a
// recognized composer can participate, even on a very tall grid. Decline wide
// grids rather than classifying a truncated line whose unseen suffix matters.
const MAX_COLS: u16 = 512;
const COMPOSER_LOOKBACK: u16 = 5;

/// Read a complete, visible physical line into reusable scratch. None of the
/// cues requires combining marks; don't copy unbounded marks or silently strip
/// them into a false match. A continuation isn't an independently anchored row.
fn live_line<'a>(grid: &Terminal, row: u16, scratch: &'a mut String) -> Option<&'a str> {
    let cols = grid.size().cols();
    if row > 0
        && grid
            .cell(cols - 1, row - 1)?
            .flags
            .contains(Flags::WRAPLINE)
    {
        return None;
    }
    scratch.clear();
    for col in 0..cols {
        let cell = grid.cell(col, row)?;
        if cell.flags.intersects(Flags::WRAPLINE | Flags::HIDDEN)
            || cell.zerowidth().is_some_and(|marks| !marks.is_empty())
        {
            return None;
        }
        if !cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            scratch.push(cell.c);
        }
    }
    Some(scratch.trim_end_matches(' '))
}

fn divider(line: &str) -> bool {
    line.starts_with("────") && line.trim_start_matches('─').is_empty()
}

// Codex's active status includes both a live timer and the interrupt binding.
// Neither the assistant's bullet marker nor the word "Working" alone suffices.
fn codex_activity(line: &str) -> bool {
    let Some((label, elapsed)) = line
        .strip_prefix("• ")
        .or_else(|| line.strip_prefix("◦ "))
        .and_then(|line| line.strip_suffix(" • esc to interrupt)"))
        .and_then(|line| line.rsplit_once(" ("))
    else {
        return false;
    };
    (matches!(label, "Working" | "Thinking") || label.starts_with("Reconnecting..."))
        && elapsed.ends_with('s')
        && elapsed.split(' ').all(|part| {
            part.strip_suffix(['h', 'm', 's'])
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

// Claude paints a rotating star, a single activity verb and an ellipsis, with
// an optional parenthesized timer. This is meaningful next to the input box,
// not a reason to search old chat messages for stars.
fn claude_activity(line: &str) -> bool {
    let Some((star, text)) = line.split_once(' ') else {
        return false;
    };
    let Some((verb, suffix)) = text.split_once('…') else {
        return false;
    };
    matches!(star, "✢" | "✳" | "✶" | "✻" | "✽")
        && !verb.is_empty()
        && verb.bytes().all(|b| b.is_ascii_alphabetic())
        && (suffix.is_empty()
            || suffix
                .strip_prefix(" (")
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(|s| s.bytes().next().is_some_and(|b| b.is_ascii_digit())))
}

fn status(line: &str) -> Option<AgentState> {
    use AgentState::*;
    Some(match line {
        "Working..." | "Working…" | "Thinking..." | "Thinking…" => Working,
        "Waiting for input"
        | "Waiting for input..."
        | "Waiting for input…"
        | "Ready for input"
        | "Continue? [y/N]"
        | "Continue? [Y/n]"
        | "Approval required"
        | "Waiting for approval"
        | "Permission required"
        | "△ Permission required"
        | "Allow command? [y/N]" => WaitingForInput,
        "Task blocked" | "Rate limited; retrying" => Blocked,
        "Task complete" | "Task complete." | "Task completed successfully." | "✓ Task complete" => {
            Done
        }
        "Task failed"
        | "Task failed."
        | "✗ Task failed"
        | "Error: authentication failed"
        | "Error: context window exceeded" => Error,
        _ if codex_activity(line) => Working,
        _ if line.strip_suffix(" Working").is_some_and(|spinner| {
            matches!(
                spinner,
                "⠋" | "⠙" | "⠹" | "⠸" | "⠼" | "⠴" | "⠦" | "⠧" | "⠇" | "⠏"
            )
        }) =>
        {
            Working
        }
        _ => return None,
    })
}

impl Adapter for Screen {
    type Input = Terminal;

    fn observe(&self, grid: &Terminal) -> Option<Observation> {
        if grid.size().cols() > MAX_COLS {
            return None;
        }
        let (col, row) = grid.cursor();
        let mut scratch = String::with_capacity(usize::from(grid.size().cols()));
        let line = live_line(grid, row, &mut scratch)?;
        let state = match line {
            "› Ask Codex to do anything"
                if col == 2 && grid.modes().contains(TermMode::SHOW_CURSOR) =>
            {
                // Codex keeps the placeholder visible *during* a turn. Only the
                // nearest activity row can override it. A past error/result or
                // a status above any intervening response is just transcript.
                let mut state = AgentState::WaitingForInput;
                for y in (row.saturating_sub(COMPOSER_LOOKBACK)..row).rev() {
                    let Some(text) = live_line(grid, y, &mut scratch) else {
                        break;
                    };
                    if text.is_empty() || text.starts_with("  └ Connection failed:") {
                        continue;
                    }
                    if codex_activity(text) {
                        state = AgentState::Working;
                    }
                    break;
                }
                state
            }
            "❯" if col <= 2 && grid.modes().contains(TermMode::SHOW_CURSOR) => {
                // A lone chevron is also a common shell prompt. Require the
                // upper and lower borders of the empty Claude-style input box.
                if !divider(live_line(grid, row.checked_sub(1)?, &mut scratch)?)
                    || !divider(live_line(grid, row + 1, &mut scratch)?)
                {
                    return None;
                }
                let mut state = AgentState::WaitingForInput;
                for y in (row.saturating_sub(COMPOSER_LOOKBACK)..row - 1).rev() {
                    let Some(text) = live_line(grid, y, &mut scratch) else {
                        break;
                    };
                    if !text.is_empty() {
                        if claude_activity(text) {
                            state = AgentState::Working;
                        }
                        break;
                    }
                }
                state
            }
            // Streaming CLIs often leave the cursor just after CRLF. Don't
            // search further up if the last printed line isn't itself a cue.
            "" if col == 0 => status(live_line(grid, row.checked_sub(1)?, &mut scratch)?)?,
            line => status(line)?,
        };
        Some(Observation::new(state))
    }
}

#[cfg(test)]
mod tests {
    use crate::Size;

    use super::*;
    use AgentState::*;

    fn state(t: &Terminal) -> Option<AgentState> {
        Screen.observe(t).map(|o| o.state)
    }

    #[test]
    fn repaints_replace_states_without_retaining_erased_text() {
        let mut t = Terminal::new(Size::default());
        for (line, expected) in [
            ("⠧ Working", Working),
            ("Continue? [y/N]", WaitingForInput),
            ("△ Permission required", WaitingForInput),
            ("Rate limited; retrying", Blocked),
            ("✗ Task failed", Error),
            ("✓ Task complete\r\n", Done),
        ] {
            t.feed(b"\r\x1b[2K\x1b[33m");
            t.feed(line.as_bytes());
            assert_eq!(state(&t), Some(expected));
        }
        t.feed(b"ordinary output");
        assert_eq!(state(&t), None);
    }

    #[test]
    fn live_composer_separates_transcript_from_interruptible_work() {
        let mut t = Terminal::new(Size::default());
        t.feed("◦ Reconnecting... waiting for network (1s • esc to interrupt)\r\n  └ Connection failed: error sending request\r\n\r\n\r\n› Ask Codex to do anything\x1b[3G".as_bytes());
        assert_eq!(state(&t), Some(Working));
        t.feed("\x1b[2;1H\x1b[2K✓ Task complete\x1b[5;3H".as_bytes());
        assert_eq!(state(&t), Some(WaitingForInput));
        t.feed(b"\x1b[?25l");
        assert_eq!(state(&t), None);
    }

    #[test]
    fn boxed_input_is_not_a_shell_or_quoted_prompt() {
        let mut t = Terminal::new(Size::default());
        t.feed("Permission required\r\n──────\r\n❯ \r\n──────\x1b[3;3H".as_bytes());
        assert_eq!(state(&t), Some(WaitingForInput));
        t.feed("\x1b[1;1H\x1b[2K✻ Thinking… (8s · 24 tokens)\x1b[3;3H".as_bytes());
        assert_eq!(state(&t), Some(Working));
        t.feed(b"\x1b[4;1H\x1b[2K\x1b[3;3H");
        assert_eq!(state(&t), None);
        for line in [
            "> Task failed",
            "echo 'Waiting for input'",
            "  Working...",
            "Working... with clay",
            "• A story (soon • esc to interrupt)",
            "Error: this example is quoted",
            "Task complete\u{301}",
            "\x1b[8mPermission required\x1b[0m",
        ] {
            t.feed(b"\r\x1b[2K");
            t.feed(line.as_bytes());
            assert_eq!(state(&t), None, "{line:?}");
        }
    }

    #[test]
    fn soft_wrap_does_not_create_an_anchored_cue() {
        let mut t = Terminal::new(Size::new(20, 4).unwrap());
        t.feed(b"an example follows: Task failed");
        assert_eq!(t.row_text(1).as_deref(), Some("Task failed"));
        assert_eq!(state(&t), None);
    }

    #[test]
    fn observes_live_alternate_instead_of_scrolled_view_or_parked_primary() {
        let mut t = Terminal::with_scrollback(Size::new(40, 3).unwrap());
        t.feed(b"Task failed\r\none\r\ntwo\r\nWaiting for input");
        t.scroll_up(1);
        assert_eq!(t.view_row_text(0).as_deref(), Some("Task failed"));
        assert_eq!(state(&t), Some(WaitingForInput));
        t.feed(b"\x1b[?1049h\x1b[HWorking...");
        assert_eq!(state(&t), Some(Working));
        t.feed(b"\x1b[2J\x1b[H");
        assert_eq!(state(&t), None);
        t.feed(b"\x1b[?1049l");
        assert_eq!(state(&t), Some(WaitingForInput));
    }
}
