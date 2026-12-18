//! The session list's summary and title.
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{AgentActivity, ObservedActivity, TitleSource, TurnFailure};
use crate::interaction::{Asked, PromptId};
use unicode_segmentation::UnicodeSegmentation as _;

/// A session list row, read without decoding the session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionSummary {
    /// The user's title, else the newest automatic one, else the first text the user sent
    /// the root agent, as a `Prompt` title.
    pub title: Option<SessionTitle>,
    /// When the session last did something: its newest record that
    /// [`is_activity`](crate::session::SessionEvent::is_activity).
    pub last_millis: i64,
    /// How many entries the journal holds.
    pub entries: u64,
    /// The root agent's applied mode.
    pub mode: Option<crate::config::mode::ModeName>,
    pub turn: RootTurn,
    /// What the session asks that nobody has answered, which only a session open where
    /// the list is read asks.
    pub asking: Asking,
    /// The start of the root's newest answer.
    pub reply: Option<ReplyLine>,
}

impl SessionSummary {
    /// The row as a session nobody holds open shows it: asking nothing, as its prompts went
    /// with it, and its turn stopped interrupted if it was working, as resuming reads it.
    pub fn closed(self) -> Self {
        let turn = match self.turn {
            RootTurn::Working { .. } => RootTurn::Stopped(TurnFailure::Interrupted),
            turn => turn,
        };
        Self {
            asking: Asking::default(),
            turn,
            ..self
        }
    }
}

/// Where the root agent's turn stands.
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    skyhook_base::enums::Kinds,
)]
#[kinds(name = TurnKind, serde(rename_all = "snake_case"))]
pub enum RootTurn {
    /// Between turns. A root that closed idle with deliveries pending is, yet resumes
    /// interrupted.
    #[default]
    Idle,
    /// Mid-turn since `since` (epoch milliseconds), which only a session open where the
    /// list is read is.
    Working { since: i64 },
    /// Its turn stopped, which resuming continues.
    Stopped(TurnFailure),
}

impl RootTurn {
    /// The turn of a root whose activity is `activity`.
    pub fn of(activity: Option<&ObservedActivity>) -> Self {
        match activity {
            Some(ObservedActivity {
                state: AgentActivity::Stopped(failure),
                ..
            }) => Self::Stopped(failure.clone()),
            Some(activity) if activity.state.is_busy() => Self::Working {
                since: activity.since,
            },
            _ => Self::Idle,
        }
    }
}

/// How many approvals, and how many questions, a session asks that nobody has answered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Asking {
    pub approvals: u32,
    pub questions: u32,
}

impl Asking {
    /// What `prompts` ask: one approval each, and each question of every batch.
    pub fn of(prompts: &BTreeMap<PromptId, Arc<Asked>>) -> Self {
        let count = |count: usize| u32::try_from(count).unwrap_or(u32::MAX);
        prompts
            .values()
            .fold(Self::default(), |asking, asked| match &**asked {
                Asked::Approval(_) => Self {
                    approvals: asking.approvals.saturating_add(1),
                    ..asking
                },
                Asked::Questions { questions, .. } => Self {
                    questions: asking.questions.saturating_add(count(questions.len())),
                    ..asking
                },
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a first prompt holds no control character or line break")]
pub struct NotAFirstPrompt;

skyhook_base::string_newtype! {
    /// The first text a session's root was sent, its words without its layout: what a
    /// search finds a session by besides its title, and its title while it is titled by
    /// its prompt.
    pub struct FirstPrompt(NotAFirstPrompt) = |prompt| {
        (!prompt.chars().any(breaks)).then_some(()).ok_or(NotAFirstPrompt)
    };
}

/// Whether `char` is one a [`FirstPrompt`] holds as a space: a control character, which
/// SQL's text functions may stop at, or a line or paragraph break.
fn breaks(char: char) -> bool {
    char.is_control() || BREAKS.contains(&char)
}

impl FirstPrompt {
    /// `prompt`, each control character and line break a space.
    pub fn of(prompt: &str) -> Self {
        let spaced: String = (prompt.chars())
            .map(|char| if breaks(char) { ' ' } else { char })
            .collect();
        Self::try_from(spaced).expect("its breaks made spaces")
    }
}

/// The most characters a [`ReplyLine`] holds.
pub const REPLY_CHARS: usize = 160;

/// A reply line holds one line of at most [`REPLY_CHARS`] characters, some of which a
/// reader sees, and no control character.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a reply line is one line of at most {REPLY_CHARS} characters with text")]
pub struct NotALine;

skyhook_base::string_newtype! {
    /// The start of an answer, shown to people as plain text: its first line with text,
    /// trimmed and cut short.
    pub struct ReplyLine(NotALine) = |line| {
        let unbroken = !line.chars().any(|char| char.is_control() || BREAKS.contains(&char));
        let fits = unbroken && line.chars().count() <= REPLY_CHARS;
        (fits && line.chars().any(shows)).then_some(()).ok_or(NotALine)
    };
}

/// What ends a line of an answer.
const BREAKS: [char; 3] = ['\n', '\u{2028}', '\u{2029}'];

/// Whether a reader sees `char`: it takes room on the line and is no space.
fn shows(char: char) -> bool {
    !char.is_whitespace()
        && unicode_width::UnicodeWidthChar::width(char).is_some_and(|width| width > 0)
}

impl ReplyLine {
    /// The start of `answer`, a response's visible text: its first line a reader sees
    /// anything of once each control character is a space, trimmed and cut to the whole
    /// characters a reader sees that fit in [`REPLY_CHARS`] characters, so a mark is never
    /// cut from what it marks. None for an answer that shows nothing.
    pub fn of(answer: &str) -> Option<Self> {
        answer.split(BREAKS).find_map(|line| {
            let spaced: String = (line.chars())
                .map(|char| if char.is_control() { ' ' } else { char })
                .collect();
            let line = spaced.trim();
            let mut counted = 0;
            let cut = line.grapheme_indices(true).find_map(|(at, grapheme)| {
                counted += grapheme.chars().count();
                (counted > REPLY_CHARS).then_some(at)
            });
            let line = cut.map_or(line, |at| &line[..at]).trim_end();
            Self::try_from(line.to_owned()).ok()
        })
    }
}

/// A session's title and where it came from.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTitle {
    pub text: String,
    pub source: TitleSource,
}

impl SessionTitle {
    /// The title `text` from `source` makes: one taken from a prompt is that prompt's
    /// opening, as derived from it, and none where the prompt has no words, as one that
    /// only attaches has none; a person's or a summary's is as written.
    pub fn of(text: String, source: TitleSource) -> Option<Self> {
        let text = match source {
            TitleSource::Prompt if text.trim().is_empty() => return None,
            TitleSource::Prompt => FirstPrompt::of(&text).into(),
            TitleSource::User | TitleSource::Generated => text,
        };
        Some(Self { text, source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{AgentId, SessionId};
    use crate::tool::policy::AuthorizationRequest;

    /// Each approval counts once, and each question of every batch once.
    #[test]
    fn asking_counts_each_question_and_each_approval() {
        let agent = AgentId::root(SessionId::from_bytes([1; 16]));
        let batch = |headers: &[&str]| Asked::Questions {
            questions: headers
                .iter()
                .map(|header| crate::agent::tests::question(header))
                .collect(),
            agent: agent.clone(),
            background: false,
        };
        let approval = Asked::Approval(AuthorizationRequest {
            agent: agent.clone(),
            job: skyhook_base::job::JobId::new(1).unwrap(),
            parent: None,
            tool: "exec".into(),
            permissions: Vec::new(),
            arguments: serde_json::Value::Null,
        });
        let prompts = [batch(&["a", "b"]), approval, batch(&["c"])];
        let prompts = (0..).map(PromptId).zip(prompts.map(Arc::new)).collect();
        let asking = Asking {
            approvals: 1,
            questions: 3,
        };
        assert_eq!(Asking::of(&prompts), asking);
    }

    /// Closed, a row asks nothing, and a turn it was working in reads as interrupted; a
    /// turn between or stopped stays as it was.
    #[test]
    fn a_closed_row_asks_nothing_and_works_no_more() {
        let summary = |turn| SessionSummary {
            title: None,
            last_millis: 1,
            entries: 2,
            mode: None,
            turn,
            asking: Asking {
                approvals: 1,
                questions: 2,
            },
            reply: None,
        };
        let interrupted = RootTurn::Stopped(TurnFailure::Interrupted);
        let cancelled = RootTurn::Stopped(TurnFailure::Cancelled);
        let turns = [
            (RootTurn::Working { since: 7 }, interrupted),
            (RootTurn::Idle, RootTurn::Idle),
            (cancelled.clone(), cancelled),
        ];
        for (turn, closed) in turns {
            let asking = Asking::default();
            assert_eq!(
                summary(turn).closed(),
                SessionSummary {
                    asking,
                    ..summary(closed)
                }
            );
        }
    }

    /// A busy root works since its turn began; a stopped one is stopped however long ago.
    #[test]
    fn a_busy_root_works_since_its_turn_began() {
        let activity = |state| ObservedActivity {
            state,
            since: 7,
            queued: Vec::new(),
            held: false,
        };
        let turn = |state| RootTurn::of(Some(&activity(state)));
        assert_eq!(turn(AgentActivity::Tools), RootTurn::Working { since: 7 });
        let interrupted = TurnFailure::Interrupted;
        let stopped = turn(AgentActivity::Stopped(interrupted.clone()));
        assert_eq!(stopped, RootTurn::Stopped(interrupted));
        assert_eq!(turn(AgentActivity::Idle), RootTurn::Idle);
    }

    /// A first prompt is the whole prompt, each control character and line break a space,
    /// and one with either is refused where it is read; a title taken from a prompt is
    /// that same text, and a prompt with no words gives none.
    #[test]
    fn a_first_prompt_is_the_prompt_without_its_layout() {
        let prompt = format!("{}\ntail", "é".repeat(600));
        let first = FirstPrompt::of(&prompt);
        assert_eq!(first.as_str(), format!("{} tail", "é".repeat(600)));
        let spaced = FirstPrompt::of("a\0b\nc\u{2028}d\te");
        assert_eq!(spaced.as_str(), "a b c d e");
        for refused in [prompt.as_str(), "a\0b", "two\nlines", "a\u{2029}b"] {
            let decoded = serde_json::from_value::<FirstPrompt>(serde_json::json!(refused));
            assert!(decoded.is_err(), "{refused:?}");
        }
        let titled = |text: &str, source| SessionTitle::of(text.to_owned(), source);
        let text = |source| titled(&prompt, source).map(|title| title.text);
        assert_eq!(text(TitleSource::Prompt).as_deref(), Some(first.as_str()));
        assert_eq!(text(TitleSource::User), Some(prompt.clone()));
        assert_eq!(titled(" \n", TitleSource::Prompt), None);
    }

    /// An answer's line is its first a reader sees anything of, ended by any line or
    /// paragraph break, its control characters spaces, trimmed and cut at the limit, never
    /// between a character and its mark; an answer of blank or invisible lines has none,
    /// and a line that is not one is refused where it is read.
    #[test]
    fn a_reply_line_is_an_answers_first_line_with_text() {
        let line = |answer: &str| ReplyLine::of(answer).map(String::from);
        assert_eq!(
            line("\n \n  First\tline \nsecond"),
            Some("First line".into())
        );
        assert_eq!(line("\u{1b}\n\u{1b}[1mBold"), Some("[1mBold".into()));
        assert_eq!(line(" \n\t\n"), None);
        assert_eq!(line("one\u{2028}two\u{2029}three"), Some("one".into()));
        assert_eq!(
            line("\u{200b}\u{200b}\n\u{feff}\nShown"),
            Some("Shown".into())
        );
        let long = format!("{} tail", "é".repeat(REPLY_CHARS - 1));
        let cut = "é".repeat(REPLY_CHARS - 1);
        assert_eq!(line(&long), Some(cut.clone()));
        let marked = format!("{cut}e\u{301}");
        assert_eq!(line(&marked), Some(cut));
        let unread = [
            "two\nlines",
            "a\u{2028}b",
            "a\u{2029}b",
            "",
            "\u{200b}",
            "\u{feff}",
        ];
        for unread in unread.into_iter().chain([&*"x".repeat(REPLY_CHARS + 1)]) {
            let decoded = serde_json::from_value::<ReplyLine>(serde_json::json!(unread));
            assert!(decoded.is_err(), "{unread:?}");
        }
    }
}
