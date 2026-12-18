//! Where the read of an image a session's screen shows stands, which decides when it is
//! asked for: once while what it is read from can be reached, and again only once that can
//! be reached again after a read that failed.

/// The read of one image.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fetch {
    #[default]
    Unread,
    Reading,
    Read,
    /// It failed while what it is read from was reached for this count of times.
    Failed(u64),
}

impl Fetch {
    /// Whether to read it now, what it is read from reached for the `reached`th time: then it
    /// is being read.
    pub fn ask(&mut self, reached: u64) -> bool {
        match *self {
            Self::Reading | Self::Read => false,
            Self::Failed(at) if at == reached => false,
            Self::Unread | Self::Failed(_) => {
                *self = Self::Reading;
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image is asked for once; one that failed is not asked again however often it is
    /// drawn, until what it is read from can be reached again.
    #[test]
    fn a_failed_read_is_asked_again_only_once_its_source_is_reached_again() {
        let mut fetch = Fetch::default();
        assert!(fetch.ask(1));
        assert!(!fetch.ask(1), "one read at a time");
        fetch = Fetch::Failed(1);
        assert!(!fetch.ask(1), "drawn again, nothing is asked");
        assert!(fetch.ask(2));
        fetch = Fetch::Read;
        assert!(!fetch.ask(3));
    }
}
