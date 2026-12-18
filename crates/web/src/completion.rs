//! Completing a machine's directory as its path is typed: what the path typed so far asks
//! of the machine, which answer it holds shows, when it asks again, and what is
//! highlighted of the names shown.

use skyhook_base::files::{Beginning, DirectoryNames};
use skyhook_base::path::TargetPath;

/// What a path typed so far asks of its machine: the deepest whole directory it names,
/// everything before its last `/` (the root where that is nothing), and what the next
/// name begins with, everything after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asked {
    pub dir: TargetPath,
    pub beginning: Beginning,
    /// What is typed up to its last `/`, and that `/`.
    stem: String,
}

impl Asked {
    /// What `typed` asks: nothing before it names a whole directory.
    pub fn of(typed: &str) -> Option<Self> {
        let (stem, rest) = typed.rsplit_once('/')?;
        let dir = match stem {
            "" => "/",
            stem => stem,
        };
        Some(Self {
            dir: TargetPath::new(dir),
            beginning: Beginning(rest.to_owned()),
            stem: format!("{stem}/"),
        })
    }

    /// The path the directory `name` completes this to, which ends with `/`, so its own
    /// directories are what it asks next.
    pub fn completed(&self, name: &str) -> String {
        format!("{}{name}/", self.stem)
    }

    /// Whether the names answering this hold the first of those answering `now`: of the
    /// same directory, by a beginning that `now`'s extends, hidden names alike.
    fn covers(&self, now: &Self) -> bool {
        self.dir == now.dir
            && now.beginning.0.starts_with(&self.beginning.0)
            && self.beginning.hidden() == now.beginning.hidden()
    }
}

/// The answer a field holds, and what it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    asked: Asked,
    names: DirectoryNames,
}

impl Listed {
    /// `names`, answering `asked`, as the typing is `now`: none once what is typed has
    /// moved on from what they can answer.
    pub fn arrived(asked: Asked, names: DirectoryNames, now: Option<&Asked>) -> Option<Self> {
        now.is_some_and(|now| asked.covers(now))
            .then_some(Self { asked, names })
    }

    /// The names held that `now` matches, in name order, the first of all those that do:
    /// none where these cannot answer it.
    pub fn shown(&self, now: &Asked) -> Vec<String> {
        if !self.asked.covers(now) {
            return Vec::new();
        }
        let matched = self.names.names.iter();
        let matched = matched.filter(|name| now.beginning.matches(name));
        matched.cloned().collect()
    }

    /// Whether what is held is all that asking for `now` would answer: every name it
    /// matches, sorting before the last held where more matched what was asked, or the
    /// answer to `now` itself.
    fn answers(&self, now: &Asked) -> bool {
        let (asked, names) = (&self.asked, &self.names);
        let beginning = &now.beginning.0;
        let past = |last: &String| last > beginning && !last.starts_with(beginning.as_str());
        asked.covers(now)
            && (asked.beginning == now.beginning
                || !names.more
                || names.names.last().is_some_and(past))
    }
}

/// When a field asks its machine, as its typing becomes what it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ask {
    /// It need not: nothing is typed that names a directory, what it holds answers it,
    /// or what it awaits will.
    Not,
    /// At once: it names another directory than it asked of last.
    Now(Asked),
    /// Once the typing pauses: what it holds of the directory answers only the first.
    Paused(Asked),
}

impl Ask {
    /// When to ask as the typing is `now`, holding `held` and awaiting the answer to
    /// `awaited`.
    pub fn as_typed(now: Option<&Asked>, held: Option<&Listed>, awaited: Option<&Asked>) -> Self {
        let Some(now) = now else {
            return Self::Not;
        };
        if held.is_some_and(|held| held.answers(now))
            || awaited.is_some_and(|awaited| awaited.covers(now))
        {
            return Self::Not;
        }
        let last = awaited.or(held.map(|held| &held.asked));
        match last.is_some_and(|last| last.dir == now.dir) {
            true => Self::Paused(now.clone()),
            false => Self::Now(now.clone()),
        }
    }
}

/// A key that moves the highlight through the names shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
    Down,
    Up,
}

impl Move {
    /// The name highlighted of `shown` once this moves from `from`, wrapping at either end.
    pub fn from(self, from: Option<usize>, shown: usize) -> Option<usize> {
        let last = shown.checked_sub(1)?;
        Some(match (self, from) {
            (Self::Down, Some(at)) if at < last => at + 1,
            (Self::Down, _) => 0,
            (Self::Up, Some(at)) if at > 0 && at <= last => at - 1,
            (Self::Up, _) => last,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(typed: &str) -> Asked {
        Asked::of(typed).unwrap()
    }

    fn held(typed: &str, names: &[&str], more: bool) -> Listed {
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        let names = DirectoryNames { names, more };
        Listed::arrived(asked(typed), names, Some(&asked(typed))).unwrap()
    }

    /// What is typed asks for the directory before its last `/`, the root for one that
    /// starts there, of the names that begin with what follows it, and nothing before a
    /// `/`; a name taken completes it as typed, ending with `/`.
    #[test]
    fn a_path_asks_for_the_directory_before_its_last_slash() {
        let split = |typed: &str| {
            Asked::of(typed).map(|asked| (asked.dir.as_str().to_owned(), asked.beginning.0))
        };
        let pair = |dir: &str, beginning: &str| Some((dir.to_owned(), beginning.to_owned()));
        assert_eq!(split("~/"), pair("~", ""));
        assert_eq!(split("~/programming/sk"), pair("~/programming", "sk"));
        assert_eq!(split("/"), pair("/", ""));
        assert_eq!(split("/us"), pair("/", "us"));
        assert_eq!(split("work/a b"), pair("work", "a b"));
        assert_eq!(split("~"), None);
        assert_eq!(split(""), None);
        assert_eq!(asked("~/pro").completed("programming"), "~/programming/");
        assert_eq!(asked("/").completed("usr"), "/usr/");
    }

    /// The field asks at once for a directory it has not asked of, waits for a pause to
    /// ask again of the same one where what it holds answers only the first names, and
    /// asks nothing where what it holds, or the answer it awaits, answers what is typed.
    #[test]
    fn a_field_asks_once_per_directory_and_again_only_on_a_pause() {
        let now = |typed: &str| Asked::of(typed);
        let ask = |typed: &str, held: Option<&Listed>, awaited: Option<&str>| {
            let awaited = awaited.map(asked);
            Ask::as_typed(now(typed).as_ref(), held, awaited.as_ref())
        };
        assert_eq!(ask("~", None, None), Ask::Not);
        assert_eq!(ask("~/", None, None), Ask::Now(asked("~/")));
        assert_eq!(ask("~/p", None, Some("~/")), Ask::Not);
        assert_eq!(ask("~/.c", None, Some("~/")), Ask::Paused(asked("~/.c")));
        assert_eq!(ask("~/p/", None, Some("~/")), Ask::Now(asked("~/p/")));

        let whole = held("~/", &["alpha", "beta"], false);
        assert_eq!(ask("~/al", Some(&whole), None), Ask::Not);
        let alone = held("~/", &["alpha"], false);
        assert_eq!(ask("~/alp", Some(&alone), None), Ask::Not);
        assert_eq!(ask("~/.", Some(&whole), None), Ask::Paused(asked("~/.")));
        let first = held("~/d", &["d1", "d2", "e"], true);
        assert_eq!(ask("~/d", Some(&first), None), Ask::Not);
        assert_eq!(ask("~/d1", Some(&first), None), Ask::Not);
        assert_eq!(ask("~/e", Some(&first), None), Ask::Paused(asked("~/e")));
        let all_d = held("~/d", &["d1", "d2"], true);
        assert_eq!(ask("~/d2", Some(&all_d), None), Ask::Paused(asked("~/d2")));
        assert_eq!(ask("~/", Some(&all_d), None), Ask::Paused(asked("~/")));
    }

    /// What is held shows the names that match what is typed while it can answer it, and
    /// an answer arriving once what is typed has moved on from it is dropped.
    #[test]
    fn a_held_answer_shows_what_matches_and_a_late_one_is_dropped() {
        let held = held("~/", &["alpha", "beta"], false);
        assert_eq!(held.shown(&asked("~/a")), ["alpha"]);
        assert_eq!(held.shown(&asked("~/x")), Vec::<String>::new());
        assert_eq!(held.shown(&asked("/")), Vec::<String>::new());
        let names = DirectoryNames::default();
        let arrived =
            |now: &str| Listed::arrived(asked("~/a"), names.clone(), Asked::of(now).as_ref());
        assert!(arrived("~/ab").is_some());
        assert!(arrived("~/").is_none());
        assert!(arrived("~/a/").is_none());
        assert!(arrived("").is_none());
    }

    /// Down and Up move the highlight through the names shown, from either end where none
    /// is highlighted, wrapping past each end.
    #[test]
    fn the_arrows_move_the_highlight_and_wrap() {
        assert_eq!(Move::Down.from(None, 3), Some(0));
        assert_eq!(Move::Down.from(Some(1), 3), Some(2));
        assert_eq!(Move::Down.from(Some(2), 3), Some(0));
        assert_eq!(Move::Up.from(None, 3), Some(2));
        assert_eq!(Move::Up.from(Some(0), 3), Some(2));
        assert_eq!(Move::Up.from(Some(5), 3), Some(2));
        assert_eq!(Move::Down.from(Some(5), 3), Some(0));
        assert_eq!(Move::Down.from(None, 0), None);
    }
}
