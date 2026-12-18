//! Text for a terminal: previews, numbers, spans, tables and pages.
use skyhook::product::text::Table;
use skyhook_base::label::escape_controls;
use skyhook_display::product::page::{Align, Block, FactValue, Page, StageState};
use std::fmt::Write as _;
use unicode_width::UnicodeWidthStr;

/// Normalize only as much text as the preview needs, without allocating a full
/// normalized copy. Whitespace-only tails still have to be inspected to preserve
/// the distinction between an exact fit and a truncated preview.
pub fn brief(value: &str, limit: usize) -> String {
    let mut text = String::with_capacity(value.len().min(limit.saturating_add(3)));
    let mut remaining = limit;
    let mut whitespace = false;
    let mut started = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            whitespace |= started;
            continue;
        }
        if whitespace {
            if remaining == 0 {
                text.push('…');
                return text;
            }
            text.push(' ');
            remaining -= 1;
            whitespace = false;
        }
        if remaining == 0 {
            text.push('…');
            return text;
        }
        text.push(ch);
        remaining -= 1;
        started = true;
    }
    text
}

/// `table` as aligned plain text with a rule under the header, for a terminal: control
/// characters in cells are escaped.
pub fn table(table: &Table, output: &mut String) {
    let align = |column| match column < table.numeric_from {
        true => Align::Left,
        false => Align::Right,
    };
    grid(table.header, &table.rows, align, output);
}

fn grid(
    header: &[&str],
    rows: &[Vec<String>],
    align: impl Fn(usize) -> Align,
    output: &mut String,
) {
    let rows: Vec<Vec<String>> = (rows.iter())
        .map(|row| {
            row.iter()
                .map(skyhook_base::label::escape_controls)
                .collect()
        })
        .collect();
    let mut widths = Vec::new();
    widen(&mut widths, header.iter().copied());
    for row in &rows {
        widen(&mut widths, row.iter().map(String::as_str));
    }
    let mut line = |cells: &[&str]| {
        let mut line = String::new();
        for (column, (cell, width)) in cells.iter().zip(&widths).enumerate() {
            let pad = " ".repeat(width - cell.width());
            let (before, after) = match align(column) {
                Align::Left => ("", pad.as_str()),
                Align::Right => (pad.as_str(), ""),
            };
            let gap = if column > 0 { "  " } else { "" };
            let _ = write!(line, "{gap}{before}{cell}{after}");
        }
        let _ = writeln!(output, "{}", line.trim_end());
    };
    line(header);
    let rule: Vec<_> = widths.iter().map(|width| "─".repeat(*width)).collect();
    line(&rule.iter().map(String::as_str).collect::<Vec<_>>());
    for row in &rows {
        line(&row.iter().map(String::as_str).collect::<Vec<_>>());
    }
}

/// Grow `widths` to fit one more row's cells, adding columns the row introduces.
pub(crate) fn widen<'a>(widths: &mut Vec<usize>, row: impl IntoIterator<Item = &'a str>) {
    for (column, cell) in row.into_iter().enumerate() {
        if column == widths.len() {
            widths.push(0);
        }
        widths[column] = widths[column].max(cell.width());
    }
}

/// `page` as plain text for a terminal: facts and stages on a line each, every panel a
/// [`table`] headed by its title and total, its rows' labels indented by their depth, and
/// every section one under its title, each set apart from what precedes it by a blank line.
/// A section lists the records it supplies, without their detail.
pub fn page(page: &Page, output: &mut String) {
    let line = |output: &mut String, line: String| {
        let _ = writeln!(output, "{}", escape_controls(line));
    };
    let separate = |output: &mut String| {
        if !output.is_empty() {
            output.push('\n');
        }
    };
    for block in &page.blocks {
        match block {
            Block::Facts(facts) => {
                let value = |value: &FactValue| match value {
                    FactValue::Cell(cell) => cell.text.clone(),
                    FactValue::Since(at) => {
                        at.told(chrono::Utc::now().timestamp_millis(), &chrono::Local)
                    }
                };
                let facts: Vec<_> = (facts.iter())
                    .map(|fact| format!("{} {}", fact.label, value(&fact.value)))
                    .collect();
                line(output, facts.join(" · "));
            }
            Block::Pipeline(stages) => {
                let stages: Vec<_> = (stages.iter())
                    .map(|stage| {
                        let state = match stage.state {
                            StageState::Done => "done",
                            StageState::Active => "active",
                            StageState::Waiting => "waiting",
                            StageState::Pending => "pending",
                            StageState::Incomplete => "incomplete",
                        };
                        format!("{} {} ({state})", stage.label, stage.value)
                    })
                    .collect();
                line(output, stages.join(" ── "));
            }
            Block::Panels(panels) => {
                for panel in panels {
                    separate(output);
                    let title = match panel.total {
                        Some(total) => format!("{} {total}", panel.title),
                        None => panel.title.clone(),
                    };
                    let header: Vec<_> = (std::iter::once(title.as_str()))
                        .chain(panel.columns.iter().map(String::as_str))
                        .collect();
                    let rows = (panel.rows.iter())
                        .map(|row| {
                            let indent = "  ".repeat(usize::from(row.depth));
                            let label = format!("{indent}{}", row.label);
                            let values = row.values.iter().map(|value| value.text.clone());
                            std::iter::once(label).chain(values).collect()
                        })
                        .collect();
                    let grid = Table {
                        header: &header,
                        numeric_from: 1,
                        rows,
                    };
                    table(&grid, output);
                }
            }
            Block::Section(section) => {
                let summary = (section.summary.as_ref())
                    .map_or_else(String::new, |summary| format!(" · {}", summary.text));
                separate(output);
                line(
                    output,
                    format!("{} {}{summary}", section.title, section.total),
                );
                if section.records.is_empty() {
                    continue;
                }
                let header: Vec<_> = section.columns.iter().map(|c| c.title.as_str()).collect();
                let rows: Vec<_> = (section.records.iter())
                    .map(|record| record.cells.iter().map(|cell| cell.text.clone()).collect())
                    .collect();
                let align =
                    |column: usize| (section.columns.get(column)).map_or(Align::Left, |c| c.align);
                grid(&header, &rows, align, output);
                let shown = section.records.len() as u64;
                if shown < section.total {
                    line(output, format!("… {shown} of {}", section.total));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A section's columns keep to the side each names: a right-aligned one pads before
    /// its cells, under a header padded the same way.
    #[test]
    fn a_sections_columns_keep_to_their_side() {
        use skyhook_display::product::page::{Column, Record, RecordKey, Section, SectionKey};
        let column = |title: &str, align| Column {
            title: title.to_owned(),
            priority: 0,
            align,
            sort: None,
        };
        let record = |name: &str, count: &str| Record {
            key: RecordKey(name.to_owned()),
            cells: vec![name.into(), count.into()],
            detail: None,
        };
        let shown = Page {
            blocks: vec![Block::Section(Section {
                key: SectionKey::new("items"),
                title: "Items".to_owned(),
                summary: None,
                total: 2,
                columns: vec![column("name", Align::Left), column("count", Align::Right)],
                records: vec![record("first", "7"), record("second", "1234567")],
            })],
        };
        let mut output = String::new();
        page(&shown, &mut output);
        let expected =
            "Items 2\nname      count\n──────  ───────\nfirst         7\nsecond  1234567\n";
        assert_eq!(output, expected);
    }
}
