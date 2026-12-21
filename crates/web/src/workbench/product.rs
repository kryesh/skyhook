//! How a product's page is laid out: its blocks in order, consecutive lines of facts kept
//! together and consecutive sections drawn as one strip of tabs; and the widths a section's
//! columns take from what they hold. Nothing here knows any product: the page carries
//! everything it shows.
use skyhook_display::product::page::{
    Align, Block, Disclosed, Fact, Page, Panel, Section, SectionKey, Stage, Toggle,
};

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

/// A tab is selected immediately, but even an empty table needs the page that opened
/// it. Closed sections already have column headers and totals, without the records.
pub fn table<'a>(
    sections: &'a [Section],
    active: &SectionKey,
    delivered: &Disclosed,
) -> Option<&'a Section> {
    delivered.limit(active)?;
    sections.iter().find(|section| section.key == *active)
}

/// A scroll marker can come back into view before its page arrives. Only extend the
/// limit the product has already answered, independently for each table and detail.
pub fn ready(delivered: &Disclosed, requested: &Disclosed, toggle: &Toggle) -> bool {
    match toggle {
        Toggle::More(section) => delivered
            .limit(section)
            .is_some_and(|limit| requested.limit(section) == Some(limit)),
        Toggle::MoreDetail(section, record) => delivered
            .detail(section, record)
            .is_some_and(|limit| requested.detail(section, record) == Some(limit)),
        _ => true,
    }
}

/// A column's width as a section's records ask for it: pixels, or the share that remains.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    Px(u32),
    Rest,
}

/// The widths of `section`'s columns: each but the last as wide as its longest entry or its
/// header, at most 200 pixels, and the last takes what remains.
pub fn widths(section: &Section) -> Vec<Width> {
    let last = section.columns.len().checked_sub(1);
    (section.columns.iter().enumerate())
        .map(|(at, column)| {
            if Some(at) == last {
                return Width::Rest;
            }
            let longest = (section.records.iter())
                .filter_map(|record| record.cells.get(at))
                .map(|cell| cell.text.chars().count())
                .max()
                .unwrap_or(0);
            let head = column.title.chars().count() as f64 * 8.5 + 26.0;
            let body = longest as f64 * 7.5 + 8.0;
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
    use skyhook_display::product::page::{Cell, Column, Record, RecordKey};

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

    #[test]
    fn switching_tabs_waits_for_the_first_page_even_when_empty() {
        let next = SectionKey::new("next");
        let mut opened = Disclosed::default();
        opened.apply(&Toggle::Section(next.clone()));
        for first in [
            section("next", &[["a long identifier", "title"]]),
            section("next", &[]),
        ] {
            let mut closed = first.clone();
            closed.records.clear();
            assert!(table(&[closed], &next, &Disclosed::default()).is_none());
            assert_eq!(
                table(std::slice::from_ref(&first), &next, &opened),
                Some(&first)
            );
        }
    }

    #[test]
    fn each_marker_waits_for_its_own_page() {
        let key = SectionKey::new("records");
        let record = RecordKey("one".to_owned());
        let table = Toggle::More(key.clone());
        let detail = Toggle::MoreDetail(key.clone(), record.clone());
        let mut requested = Disclosed::default();
        requested.apply(&Toggle::Section(key.clone()));
        assert!(!ready(&Disclosed::default(), &requested, &table));

        let first = requested.clone();
        requested.apply(&Toggle::Record(key.clone(), record));
        assert!(ready(&first, &requested, &table));
        assert!(!ready(&first, &requested, &detail));

        let both = requested.clone();
        requested.apply(&table);
        assert!(!ready(&both, &requested, &table));
        assert!(ready(&both, &requested, &detail));
        requested.apply(&detail);
        assert!(!ready(&both, &requested, &detail));
        assert!(ready(&requested, &requested, &detail));
        assert!(ready(&requested, &requested, &table));
        requested.apply(&Toggle::Section(key));
        assert!(!ready(&both, &requested, &table));
        assert!(!ready(&both, &requested, &detail));
    }

    /// Consecutive facts and consecutive sections are drawn together, each other block on
    /// its own; a section's last column takes what remains and the others their entries'.
    #[test]
    fn blocks_draw_as_parts_and_columns_take_their_entries_widths() {
        let fact = || {
            vec![Fact {
                label: "run".to_owned(),
                value: Cell::from("1").into(),
            }]
        };
        let records = section("records", &[["an id much longer than its title", "Title"]]);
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
        assert_eq!(widths(&records), [Width::Px(200), Width::Rest]);
    }
}
