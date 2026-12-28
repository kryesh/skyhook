//! The terminal frames are drawn on, in the colours chosen for it.
use super::colors::Colors;
use crossterm::{cursor::MoveTo, queue};
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use std::io::{self, Write};

/// The crossterm terminal, its cells sent as `colors` has them.
pub struct Terminal<W: Write> {
    terminal: CrosstermBackend<W>,
    colors: Colors,
}

impl<W: Write> Terminal<W> {
    pub fn new(terminal: W, colors: Colors) -> Self {
        let terminal = CrosstermBackend::new(terminal);
        Self { terminal, colors }
    }
}

impl<W: Write> Write for Terminal<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.terminal.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.terminal)
    }
}

impl<W: Write> Backend for Terminal<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        match self.colors {
            Colors::Full => self.terminal.draw(content),
            Colors::Simple => draw_simple(&mut self.terminal, content),
        }
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.terminal.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.terminal.show_cursor()
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.terminal.get_cursor_position()
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.terminal.set_cursor_position(position)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.terminal.clear()
    }
    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.terminal.clear_region(clear_type)
    }
    fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.terminal.window_size()
    }
    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.terminal)
    }
}

/// What the simple colours draw a cell with: bold, dim, reverse video and a standard
/// foreground colour, which every colour terminal has. Anything else a cell asks for
/// is left out, and any other colour is the terminal's default.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Rendition {
    bold: bool,
    dim: bool,
    reverse: bool,
    foreground: Option<u8>,
}

impl Rendition {
    /// Bright black is the simple look's one grey. Themes may draw it in the
    /// background's own colour, so text in it is sent as dim, which a terminal without
    /// dim draws as plain text, and a surface in it as reverse video. Reversed text
    /// keeps the default colours, whose contrast is the terminal's own.
    fn of(cell: &Cell) -> Self {
        let reverse = cell.modifier.contains(Modifier::REVERSED) || cell.bg == Color::DarkGray;
        Self {
            bold: cell.modifier.contains(Modifier::BOLD),
            dim: !reverse && cell.fg == Color::DarkGray,
            reverse,
            foreground: standard(cell.fg).filter(|_| !reverse),
        }
    }

    /// Each change starts from a reset, so a terminal needs none of the codes that
    /// turn one attribute off or restore the default colour.
    fn send(self, terminal: &mut impl Write) -> io::Result<()> {
        terminal.write_all(b"\x1b[0")?;
        for (set, code) in [(self.bold, 1), (self.dim, 2), (self.reverse, 7)] {
            if set {
                write!(terminal, ";{code}")?;
            }
        }
        if let Some(color) = self.foreground {
            write!(terminal, ";3{color}")?;
        }
        terminal.write_all(b"m")
    }
}

/// A standard colour's number, which SGR 30–37 count from.
fn standard(color: Color) -> Option<u8> {
    Some(match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        _ => return None,
    })
}

fn draw_simple<'a>(
    terminal: &mut impl Write,
    content: impl Iterator<Item = (u16, u16, &'a Cell)>,
) -> io::Result<()> {
    let mut sent = Rendition::default();
    let mut next = None;
    for (x, y, cell) in content {
        if next != Some((x, y)) {
            queue!(terminal, MoveTo(x, y))?;
        }
        next = Some((x + 1, y));
        let rendition = Rendition::of(cell);
        if rendition != sent {
            rendition.send(terminal)?;
            sent = rendition;
        }
        terminal.write_all(cell.symbol().as_bytes())?;
    }
    terminal.write_all(b"\x1b[0m")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    #[test]
    fn simple_colours_send_only_what_every_colour_terminal_has() {
        let grey = Color::DarkGray;
        // Everything a cell may ask for but reverse video, which the last two get.
        let all = Modifier::all().difference(Modifier::REVERSED);
        let styles = [
            Style::new().fg(Color::Cyan).add_modifier(all),
            Style::new().fg(Color::Cyan).add_modifier(all),
            Style::new().fg(grey).bg(Color::Red),
            Style::new().fg(Color::Rgb(1, 2, 3)).bg(Color::Indexed(4)),
            Style::new().fg(Color::Green).bg(grey),
            Style::new().fg(grey).add_modifier(Modifier::REVERSED),
        ];
        let cells = styles.map(|style| {
            let mut cell = Cell::new("x");
            cell.set_style(style);
            cell
        });
        // The third cell is not beside the second.
        let columns = [0, 1, 5, 6, 7, 8].into_iter();
        let mut sent = Vec::new();
        draw_simple(&mut sent, columns.zip(&cells).map(|(x, cell)| (x, 0, cell))).unwrap();
        assert_eq!(
            String::from_utf8(sent).unwrap(),
            "\x1b[1;1H\x1b[0;1;36mxx\x1b[1;6H\x1b[0;2mx\x1b[0mx\x1b[0;7mxx\x1b[0m"
        );
    }
}
