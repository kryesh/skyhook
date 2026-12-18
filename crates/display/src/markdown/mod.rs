//! Markdown as every front end reads it, so they split and title prose alike.
mod sections;

pub use sections::{Section, Source, sections};

use pulldown_cmark::{OffsetIter, Options, Parser};

/// Every Markdown consumer reads source with the same parser configuration.
pub fn events(text: &str) -> OffsetIter<'_> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    Parser::new_ext(text, options).into_offset_iter()
}
