//! The composer: the draft, its attachments and its cursor.
use super::painting::{r, rule, scroll_thumb, text};
use crate::tui::app::{App, Hit, InputTarget, Pane};
use crate::tui::composer::ComposerLayout;
use crate::tui::theme::theme;
use ratatui::style::{Modifier, Style};
use ratatui::{Frame, layout::Rect};
use std::ops::Range;

/// Both editors have already measured and clipped their glyphs. Paint only
/// their visible rows, leaving wide continuation cells in the base style.
pub(super) fn draw_input(
    frame: &mut Frame,
    rect: Rect,
    layout: &ComposerLayout,
    scroll: Option<usize>,
    focused: bool,
) -> Range<usize> {
    let visible = layout.visible(rect.height.into(), scroll);
    let buffer = frame.buffer_mut();
    let base = Style::default().fg(theme().ui.fg).bg(theme().ui.input);
    let paste = Style::default()
        .fg(theme().ui.emphasis)
        .remove_modifier(Modifier::all());
    for (offset, row) in visible.clone().enumerate() {
        let y = rect.y + offset as u16;
        buffer.set_style(r(rect.x, y, rect.width, 1), base);
        for glyph in layout.row(row) {
            let x = rect.x + glyph.column as u16;
            let mut style = if glyph.paste { paste } else { Style::default() };
            if glyph.selected {
                style = style.bg(theme().ui.selected);
            }
            if glyph.expanded {
                buffer.set_string(x, y, glyph.text, style);
            } else {
                buffer[(x, y)].set_symbol(glyph.text).set_style(style);
            }
        }
    }
    let (row, column) = layout.cursor;
    if focused && visible.contains(&row) {
        frame.set_cursor_position((
            rect.x + (column as u16).min(rect.width),
            rect.y + (row - visible.start) as u16,
        ));
    }
    visible
}

/// The root agent's message editor and its attachments.
pub(super) fn draw_composer(frame: &mut Frame, app: &mut App, layout: &ComposerLayout) {
    let rect = app.render.composer_rect;
    rule(frame, rect);
    let text_width = rect.width.saturating_sub(4);
    let height = rect.height.saturating_sub(2);
    let focused =
        app.focus == Pane::Composer && app.input_target() == InputTarget::Pane(Pane::Composer);
    let visible = draw_input(
        frame,
        r(2, rect.y + 1, text_width, height),
        layout,
        app.composer_scroll,
        focused,
    );
    let track = r(rect.width - 1, rect.y + 1, 1, height);
    let shown = visible.start as f64..visible.end as f64;
    scroll_thumb(frame, track, shown, layout.rows() as f64, theme().ui.input);
    let attachments = app.editor.attachments();
    if !attachments.is_empty() {
        let names = attachments.iter().map(|attachment| {
            match attachment.file().and_then(|file| file.file_name()) {
                Some(name) => format!("[{}]", name.to_string_lossy()),
                None => match &**attachment {
                    skyhook_media::Attachment::Text { .. } => "[text]".to_owned(),
                    skyhook_media::Attachment::Image { .. } => "[image]".to_owned(),
                },
            }
        });
        let names = names.collect::<Vec<_>>().join(" ");
        let y = rect.bottom() - 1;
        text(
            frame,
            r(2, y, text_width, 1),
            names,
            theme().ui.muted,
            theme().ui.input,
        );
        app.render
            .hits
            .push((r(0, y, rect.width, 1), Hit::Attachments));
    }
    app.render.hits.insert(0, (rect, Hit::Composer));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::composer::Composer;

    #[test]
    fn paste_and_selection_keep_their_styles_on_visible_rows() {
        let mut editor = Composer::default();
        editor.set("wide\n界\t".to_owned());
        editor.insert_paste("contents".into());
        editor.set_selection(Some(5), 12);
        let area = r(0, 0, 10, 2);
        editor.set_width(10);
        let backend = ratatui::backend::TestBackend::new(10, 2);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let frame = terminal
            .draw(|frame| {
                draw_input(frame, area, &editor.layout(), Some(1), false);
            })
            .unwrap();
        let buffer = frame.buffer;
        assert_eq!(buffer[(0, 0)].symbol(), "界");
        assert_eq!(buffer[(0, 0)].bg, theme().ui.selected);
        assert_eq!(buffer[(1, 0)].bg, theme().ui.input);
        for x in 2..6 {
            assert_eq!(buffer[(x, 0)].bg, theme().ui.selected);
        }
        assert_eq!(buffer[(0, 1)].symbol(), "[");
        for x in 0..10 {
            assert_eq!(buffer[(x, 1)].fg, theme().ui.emphasis);
            assert_eq!(buffer[(x, 1)].bg, theme().ui.selected);
        }
    }
}
