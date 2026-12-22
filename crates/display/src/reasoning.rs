//! What a front end shows of a reasoning block: one part for each section of its text, each
//! a line of its own where it is one line, else folded under its title.
use skyhook_markdown::{Section, Source, sections};

/// How a reasoning block stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningStatus {
    /// Streaming, counting from `since` (epoch milliseconds).
    Running {
        since: i64,
    },
    Complete,
    /// Its response ended before it did.
    Incomplete,
}

/// A section of a reasoning block and how it stands: earlier sections are settled, and only
/// the last carries the block's status.
pub struct Part<'a> {
    pub section: Section<'a>,
    pub status: ReasoningStatus,
}

/// What a part shows as.
pub enum Shown<'a, 'b> {
    /// One line with nothing to open: a title without a body, or a body of one line.
    Inline(&'b Source<'a>),
    /// Folded under its title, or under [`crate::words::REASONING`] where it has none,
    /// opening onto its body.
    Folded {
        title: Option<&'b Source<'a>>,
        body: &'b Source<'a>,
    },
}

/// The parts of a block of reasoning `text` that stands as `status`.
pub fn parts(text: &str, status: ReasoningStatus) -> Vec<Part<'_>> {
    let sections = sections(text);
    let last = sections.len().saturating_sub(1);
    let parts = sections
        .into_iter()
        .enumerate()
        .map(|(index, section)| Part {
            section,
            status: match index == last {
                true => status,
                false => ReasoningStatus::Complete,
            },
        });
    parts.collect()
}

impl<'a> Part<'a> {
    /// Its source lines decide, never how wide it is drawn, so wrapping never changes how
    /// it is used.
    pub fn shown(&self) -> Shown<'a, '_> {
        let Section { title, body, .. } = &self.section;
        match title {
            Some(title) if body.text.is_empty() => Shown::Inline(title),
            None if body.text.lines().nth(1).is_none() => Shown::Inline(body),
            title => Shown::Folded {
                title: title.as_ref(),
                body,
            },
        }
    }

    /// Whether a folded part is open until its reader says otherwise: while it streams.
    pub fn opens(&self) -> bool {
        matches!(self.status, ReasoningStatus::Running { .. })
    }

    /// What follows a folded part's title: that its response ended before it did.
    pub fn suffix(&self) -> Option<&'static str> {
        (self.status == ReasoningStatus::Incomplete).then_some(" · incomplete")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block is a part per section, only the last standing as the block does; a part of
    /// one line, or a title alone, shows inline, and any other folds under its title or,
    /// untitled, under none.
    #[test]
    fn a_blocks_sections_are_its_parts_inline_or_folded() {
        let text = "Intro\n\n**First**\n\nbody\nmore\n\n## Second\n\n*Third*\n\ntail";
        let running = ReasoningStatus::Running { since: 1_000 };
        let shown: Vec<_> = parts(text, running)
            .iter()
            .map(|part| {
                let shown = match part.shown() {
                    Shown::Inline(line) => (None, line.text.to_owned()),
                    Shown::Folded { title, body } => (
                        Some(title.map(|title| title.text.to_owned())),
                        body.text.to_owned(),
                    ),
                };
                (shown, part.opens(), part.suffix())
            })
            .collect();
        let folded = |title: &str, body: &str| (Some(Some(title.to_owned())), body.to_owned());
        let expected = [
            ((None, "Intro".to_owned()), false, None),
            (folded("**First**", "body\nmore"), false, None),
            ((None, "## Second".to_owned()), false, None),
            (folded("*Third*", "tail"), true, None),
        ];
        assert_eq!(shown, expected);
        let untitled = parts("one\ntwo", ReasoningStatus::Incomplete);
        let Shown::Folded { title: None, body } = untitled[0].shown() else {
            panic!("untitled reasoning of two lines folds under no title");
        };
        assert_eq!(
            (body.text, untitled[0].suffix()),
            ("one\ntwo", Some(" · incomplete"))
        );
    }
}
