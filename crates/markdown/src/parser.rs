use pulldown_cmark::{OffsetIter, Options, Parser};

/// Every Markdown consumer reads source with the same parser configuration.
pub fn events(text: &str) -> OffsetIter<'_> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    Parser::new_ext(text, options).into_offset_iter()
}

/// A safe restart point in a growing document: only leading, top-level prose
/// terminated by an actual blank line. Stop at a container, HTML or a possible
/// reference. A later definition could otherwise change an earlier link.
#[derive(Default)]
pub struct Prose {
    through: usize,
    stopped: bool,
}

impl Prose {
    /// Even the parser's reference expansion allowance depends on document
    /// length. Read possible references with the full source, never a suffix.
    pub fn resumes(text: &str, through: usize) -> bool {
        through != 0 && !text[through..].contains('[')
    }

    /// Feed each top-level block end in order. Return the byte after the
    /// separator when this block, too, can be retained across appends.
    pub fn end(
        &mut self,
        text: &str,
        tag: pulldown_cmark::TagEnd,
        span: &std::ops::Range<usize>,
    ) -> Option<usize> {
        use pulldown_cmark::TagEnd;
        if self.stopped {
            return None;
        }
        if matches!(tag, TagEnd::Paragraph | TagEnd::Heading(_))
            && text[self.through..span.start].trim().is_empty()
            && text[span.clone()].ends_with('\n')
            && text[span.end..].starts_with('\n')
            && !text[span.clone()].contains(['[', '<'])
        {
            self.through = span.end + 1;
            Some(self.through)
        } else {
            self.stopped = true;
            None
        }
    }
}
