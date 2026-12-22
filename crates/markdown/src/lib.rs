//! Markdown as every front end reads it, so they split and title prose alike.
mod parser;
mod sections;

pub use parser::{Prose, events};
pub use sections::{Section, Source, sections};
