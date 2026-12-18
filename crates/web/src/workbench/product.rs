//! How a product's page is laid out: its blocks in order, consecutive lines of facts kept
//! together and consecutive sections drawn as one strip of tabs; a panel's rows with the
//! rule that closes each group; and the widths a section's columns take from what they
//! hold. Nothing here knows any product: the page carries everything it shows.
use skyhook_display::product::page::{Align, Block, Fact, Page, Panel, PanelRow, Section, Stage};

/// A run of a page's blocks drawn as one part.
#[derive(Clone, Debug, PartialEq)]
pub enum Part<'a> {
    /// Lines of facts, one per block.
    Facts(Vec<&'a [Fact]>),
    Pipeline(&'a [Stage]),
    Panels(&'a [Panel]),
    /// Sections, each a tab of one strip.
    Sections(Vec<&'a Section>),
}

/// The parts `page` is drawn as, in its blocks' order.
pub fn parts(page: &Page) -> Vec<Part<'_>> {
    let mut parts: Vec<Part<'_>> = Vec::new();
    for block in &page.blocks {
        match (block, parts.last_mut()) {
            (Block::Facts(facts), Some(Part::Facts(lines))) => lines.push(facts),
            (Block::Facts(facts), _) => parts.push(Part::Facts(vec![facts])),
            (Block::Section(section), Some(Part::Sections(sections))) => sections.push(section),
            (Block::Section(section), _) => parts.push(Part::Sections(vec![section])),
            (Block::Pipeline(stages), _) => parts.push(Part::Pipeline(stages)),
            (Block::Panels(panels), _) => parts.push(Part::Panels(panels)),
        }
    }
    parts
}

/// Whether `row`, after `before`, closes the group above it: a row with no meter after a
/// metered row of its own depth is no part of that group, and is ruled off from it.
pub fn closes(before: Option<&PanelRow>, row: &PanelRow) -> bool {
    before.is_some_and(|before| {
        row.meter.is_none() && before.meter.is_some() && before.depth == row.depth
    })
}

/// A column's width as a section's records ask for it: pixels, or the share that remains.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    Px(u32),
    Rest,
}

/// The widths of `section`'s columns: each as wide as its longest entry or its header, at
/// most 200 pixels, and the column with the longest entry takes what remains.
pub fn widths(section: &Section) -> Vec<Width> {
    let longest: Vec<usize> = (0..section.columns.len())
        .map(|at| {
            (section.records.iter())
                .filter_map(|record| record.cells.get(at))
                .map(|cell| cell.text.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let widest = (longest.iter().enumerate())
        .max_by_key(|(at, longest)| (**longest, std::cmp::Reverse(*at)))
        .map(|(at, _)| at);
    (section.columns.iter().zip(&longest).enumerate())
        .map(|(at, (column, longest))| {
            if Some(at) == widest {
                return Width::Rest;
            }
            let head = column.title.chars().count() as f64 * 8.5 + 26.0;
            let body = *longest as f64 * 7.5 + 8.0;
            Width::Px(head.max(body).clamp(44.0, 200.0).round() as u32)
        })
        .collect()
}

/// Whether a column keeps its entries to its right.
pub fn right(align: Align) -> bool {
    align == Align::Right
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::product::page::{Cell, Column, Meter, Record, RecordKey, SectionKey};

    fn section(key: &'static str, records: &[[&str; 2]]) -> Section {
        let column = |title: &str| Column {
            title: title.to_owned(),
            priority: 0,
            align: Align::Left,
            sort: None,
        };
        Section {
            key: SectionKey::new(key),
            title: key.to_owned(),
            summary: None,
            total: records.len() as u64,
            columns: vec![column("id"), column("title")],
            records: (records.iter().enumerate())
                .map(|(at, cells)| Record {
                    key: RecordKey(at.to_string()),
                    cells: cells.iter().map(|text| Cell::from(*text)).collect(),
                    detail: None,
                })
                .collect(),
        }
    }

    /// Consecutive facts and consecutive sections are drawn together, each other block on
    /// its own; a section's longest column takes what remains and the others their own.
    #[test]
    fn blocks_draw_as_parts_and_columns_take_their_entries_widths() {
        let fact = || {
            vec![Fact {
                label: "run".to_owned(),
                value: Cell::from("1").into(),
            }]
        };
        let records = section("records", &[["#1", "A title much longer than its id"]]);
        let page = Page {
            blocks: vec![
                Block::Facts(fact()),
                Block::Facts(fact()),
                Block::Pipeline(Vec::new()),
                Block::Section(records.clone()),
                Block::Section(section("more", &[])),
                Block::Facts(fact()),
            ],
        };
        let kinds: Vec<_> = (parts(&page).iter())
            .map(|part| match part {
                Part::Facts(lines) => ("facts", lines.len()),
                Part::Pipeline(_) => ("pipeline", 1),
                Part::Panels(_) => ("panels", 1),
                Part::Sections(sections) => ("sections", sections.len()),
            })
            .collect();
        assert_eq!(
            kinds,
            [("facts", 2), ("pipeline", 1), ("sections", 2), ("facts", 1)]
        );
        assert_eq!(widths(&records), [Width::Px(44), Width::Rest]);
    }

    /// A row without a meter after a metered row of its depth closes that row's group; one
    /// deeper, or after a row with none, does not.
    #[test]
    fn an_unmetered_row_closes_the_metered_group_of_its_depth() {
        let row = |depth, metered: bool| PanelRow {
            label: String::new(),
            depth,
            values: Vec::new(),
            meter: metered.then_some(Meter { value: 1, total: 2 }),
        };
        assert!(closes(Some(&row(0, true)), &row(0, false)));
        assert!(!closes(Some(&row(1, true)), &row(0, false)));
        assert!(!closes(Some(&row(0, false)), &row(0, false)));
        assert!(!closes(None, &row(0, false)));
    }
}
