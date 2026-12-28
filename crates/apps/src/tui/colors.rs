//! How much colour the terminal is drawn in, settled once before the first frame.
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use std::io::{self, Write};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    /// The product's look, in 24-bit colour on its own background.
    Full,
    /// The terminal's own colours on its own background.
    Simple,
}

impl Colors {
    /// `SKYHOOK_COLORS` where it names a mode, then a `COLORTERM` that declares 24-bit
    /// colour, then the terminal's own word, which `ask` fetches only when neither
    /// settled it. Only a terminal that says it does not keep 24-bit colour gets the
    /// simple ones: most draw it, so one that does not say gets the full ones.
    fn select(
        forced: Option<&str>,
        colorterm: Option<&str>,
        ask: impl FnOnce() -> io::Result<Option<bool>>,
    ) -> io::Result<Self> {
        Ok(match (forced, colorterm) {
            (Some("full"), _) => Self::Full,
            (Some("simple"), _) => Self::Simple,
            (_, Some("truecolor" | "24bit")) => Self::Full,
            _ if ask()? == Some(false) => Self::Simple,
            _ => Self::Full,
        })
    }

    /// The colours for this terminal, and the input read while it was asked, which is
    /// the event stream's first. The terminal is in raw mode and nothing else reads it.
    pub fn choose() -> io::Result<(Self, Vec<Event>)> {
        let variable = |name| std::env::var(name).ok();
        let mut read = Vec::new();
        let colors = Self::select(
            variable("SKYHOOK_COLORS").as_deref(),
            variable("COLORTERM").as_deref(),
            || ask(&mut read),
        )?;
        Ok((colors, read))
    }
}

/// The channels of a background no palette holds: a terminal that draws 24-bit colour
/// keeps it, and one that approximates it reports another.
const ASKED: [&str; 3] = ["1", "2", "3"];

/// Whether the terminal reports back the 24-bit background it is given here, in the
/// form frames set one: none where it reports no rendition.
///
/// It is asked for its rendition (DECRQSS for SGR) and then, through crossterm, for its
/// cursor position. Replies come in the order of their requests and nearly every
/// terminal reports its position, so that report ends the wait for the rendition: only
/// a terminal that reports neither waits out the time crossterm allows a position.
/// Crossterm reads everything meanwhile, so no input is lost: it is all in `read` but
/// the rendition report.
///
/// A terminal that knows no such request may draw its text, which the first frame's
/// clear removes: ask once the terminal is entered and before that clear.
fn ask(read: &mut Vec<Event>) -> io::Result<Option<bool>> {
    let mut terminal = io::stdout();
    terminal.write_all(b"\x1b[48;2;1;2;3m\x1bP$qm\x1b\\\x1b[0m")?;
    terminal.flush()?;
    let _ = crossterm::cursor::position();
    while event::poll(Duration::ZERO)? {
        read.push(event::read()?);
    }
    Ok(kept(read))
}

/// Take the terminal's rendition report out of `events`: whether it holds the
/// background [`ask`] set, or none where there is no rendition in it, as when the
/// terminal refuses the request.
///
/// Crossterm reads each ESC in the delimiters as Alt on the following key unless a
/// read ends at the ESC, in which case the two arrive as separate keys.
fn kept(events: &mut Vec<Event>) -> Option<bool> {
    let key = |event: &Event| {
        let key = event.as_key_press_event()?;
        Some((key.modifiers - KeyModifiers::SHIFT, key.code))
    };
    let delimiter = |events: &[Event], marker| {
        let marker = KeyCode::Char(marker);
        match key(events.first()?)? {
            (KeyModifiers::ALT, code) if code == marker => Some(1),
            (KeyModifiers::NONE, KeyCode::Esc) => {
                (key(events.get(1)?) == Some((KeyModifiers::NONE, marker))).then_some(2)
            }
            _ => None,
        }
    };
    let (reply, report) = (0..events.len()).find_map(|start| {
        let mut end = start + delimiter(&events[start..], 'P')?;
        let mut body = String::new();
        while let Some((KeyModifiers::NONE, KeyCode::Char(c))) = key(events.get(end)?) {
            body.push(c);
            end += 1;
        }
        end += delimiter(&events[end..], '\\')?;
        (body.starts_with("0$r") || body.starts_with("1$r")).then_some((start..end, body))
    })?;
    events.drain(reply);
    // A refusal (0$r) may echo the requested 'm'. Only 1$r reports a rendition.
    let sgr = report.strip_prefix("1$r")?.strip_suffix('m')?;
    // Terminals separate a colour's parts with ':' or ';', and some put a colour
    // space, which may be empty, before its channels.
    let parts: Vec<&str> = sgr.split([':', ';']).collect();
    let background = parts.windows(2).position(|pair| pair == ["48", "2"]);
    Some(background.is_some_and(|at| {
        let channels = &parts[at + 2..];
        let spaced = channels.get(1..).unwrap_or_default();
        channels.starts_with(&ASKED) || spaced.starts_with(&ASKED)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    #[test]
    fn the_environment_decides_before_the_terminal_is_asked() {
        use Colors::{Full, Simple};
        // The terminal's answer, where it may be asked for one: whether it keeps
        // 24-bit colour, where it says.
        for (forced, colorterm, answer, expected) in [
            (Some("simple"), Some("truecolor"), None, Simple),
            (Some("full"), None, None, Full),
            (Some("full"), Some("256"), None, Full),
            (None, Some("truecolor"), None, Full),
            (Some("16"), Some("24bit"), None, Full),
            (None, None, Some(Some(true)), Full),
            (None, None, Some(Some(false)), Simple),
            (None, None, Some(None), Full),
            (Some("16"), Some("256"), Some(Some(true)), Full),
            (Some(""), Some("yes"), Some(Some(false)), Simple),
        ] {
            let ask = || Ok(answer.expect("the terminal was asked"));
            let selected = Colors::select(forced, colorterm, ask).unwrap();
            assert_eq!(selected, expected, "{forced:?} {colorterm:?} {answer:?}");
        }
    }

    /// `input` as crossterm reads what it knows no sequence in: a key for each
    /// character, with Alt for one that follows an escape in the same read.
    fn read(input: &str) -> Vec<Event> {
        let mut alt = KeyModifiers::NONE;
        let mut events = Vec::new();
        for character in input.chars() {
            if character == '\x1b' {
                alt = KeyModifiers::ALT;
                continue;
            }
            let shift = match character.is_uppercase() {
                true => KeyModifiers::SHIFT,
                false => KeyModifiers::NONE,
            };
            let key = KeyEvent::new(KeyCode::Char(character), alt | shift);
            events.push(Event::Key(key));
            alt = KeyModifiers::NONE;
        }
        if alt == KeyModifiers::ALT {
            events.push(Event::Key(KeyCode::Esc.into()));
        }
        events
    }

    #[test]
    fn escapes_at_read_boundaries_still_delimit_the_report() {
        for chunks in [
            ["a\x1b", "P1$r0m", "\x1b\\b"],
            ["a\x1bP", "1$r0m\x1b", "\\b"],
            ["a\x1b", "P1$r0m\x1b", "\\b"],
        ] {
            let mut events = chunks.into_iter().flat_map(read).collect();
            assert_eq!(kept(&mut events), Some(false), "{chunks:?}");
            assert_eq!(events, read("ab"), "{chunks:?}");
        }
    }

    #[test]
    fn a_rendition_report_is_taken_from_what_was_typed() {
        for (input, keeps, typed) in [
            // The forms terminals report the background in.
            ("\x1bP1$r0;48:2::1:2:3m\x1b\\", Some(true), ""),
            ("\x1bP1$r48:2:1:2:3m\x1b\\", Some(true), ""),
            ("\x1bP1$r0;48;2;1;2;3m\x1b\\", Some(true), ""),
            ("\x1bP1$r0;1;48:2:0:1:2:3m\x1b\\", Some(true), ""),
            // Typed around it, with a chord that begins as a report does.
            (
                "a\x1bPb\x1bP1$r0;48:2::1:2:3m\x1b\\c\x1b\\",
                Some(true),
                "a\x1bPbc\x1b\\",
            ),
            // Another colour, an approximation, no colour.
            ("\x1bP1$r0;48:2::3:2:1m\x1b\\", Some(false), ""),
            ("x\x1bP1$r0;48:5:16m\x1b\\", Some(false), "x"),
            ("\x1bP1$r0m\x1b\\", Some(false), ""),
            // A refusal, which says nothing of colour, and no report.
            ("\x1bP0$r\x1b\\y", None, "y"),
            ("x\x1bP0$rm\x1b\\y", None, "xy"),
            ("\x1bP0$r0m\x1b\\", None, ""),
            ("\x1bP1$r0m\x1b", None, "\x1bP1$r0m\x1b"),
            ("hello", None, "hello"),
            ("\x1bPq\x1b\\", None, "\x1bPq\x1b\\"),
            ("", None, ""),
        ] {
            let mut events = read(input);
            assert_eq!(kept(&mut events), keeps, "{input:?}");
            assert_eq!(events, read(typed), "{input:?}");
        }
    }
}
