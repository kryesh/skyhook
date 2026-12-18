//! What a piece of code is written in, as its front end looks its grammar up.

/// A language by its name, as a fence names one, or a file by its name, which its grammar's
/// file names and extensions tell.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Language {
    Named(String),
    File(String),
}

impl Language {
    /// The language of the file at `path`, by its name; none where the path names no file.
    pub fn file(path: &str) -> Option<Self> {
        let name = std::path::Path::new(path).file_name()?.to_str()?;
        Some(Self::File(name.to_owned()))
    }
}
