//! Host interaction contracts and streamed runtime events.

use std::collections::HashMap;

use indexmap::IndexSet;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The most characters a question's header holds.
pub const MAX_HEADER: usize = 24;

/// Why a header is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum HeaderError {
    #[error("a question header must not be blank")]
    Blank,
    #[error("a question header holds at most {MAX_HEADER} characters")]
    Long,
}

skyhook_base::string_newtype! {
    /// A question's short title: its tab among the questions asked together, unique
    /// among them, and the key its answer is filed under
    #[derive(PartialOrd, Ord)]
    pub struct QuestionHeader(HeaderError) = |header| match header {
        header if header.trim().is_empty() => Err(HeaderError::Blank),
        header if header.chars().count() > MAX_HEADER => Err(HeaderError::Long),
        _ => Ok(()),
    }, schema = schemars::json_schema!({
        "type": "string", "minLength": 1, "maxLength": MAX_HEADER, "pattern": "\\S",
    });
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    /// Short answer label
    pub label: skyhook_base::newtype::Prose,
    /// What choosing it means: its effect or tradeoff
    pub description: skyhook_base::newtype::Prose,
    /// The option you recommend: at most one, unless the question takes several
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(transform = skyhook_tools::schema::Absence::False)]
    pub recommended: bool,
    /// Only when comparing concrete artifacts beats reading descriptions. Markdown shown
    /// beside this option while it is focused: a short concrete artifact the user compares
    /// across options, such as a code or config snippet (fenced, with a
    /// language), a data shape, or a small ASCII mockup. Show only what differs from the
    /// other options, in the same framing for each; keep it under about 20 lines and 60
    /// columns. Give every option a preview or none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<skyhook_base::newtype::Prose>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub header: QuestionHeader,
    /// The complete question as Markdown, shown to the user or owning parent agent. Put
    /// lists and separate points on their own lines
    pub prompt: skyhook_base::newtype::Prose,
    /// Suggested answers with distinct labels; free-form input is always allowed. A chosen
    /// suggestion answers with its label, or {"answer": "label", "comment": "text"} with a
    /// comment
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(transform = skyhook_tools::schema::Absence::List)]
    pub options: Vec<QuestionOption>,
    /// Take several suggestions: the answer is then a list of labels and free-form text,
    /// or {"answers": [...], "comment": "text"} with a comment
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[schemars(transform = skyhook_tools::schema::Absence::False)]
    pub multiple: bool,
}

impl Question {
    /// Why the question cannot be asked: labels repeat, it recommends more than one
    /// option while taking one, or it takes several with none to choose from.
    pub fn refusal(&self) -> Option<&'static str> {
        let mut labels = std::collections::HashSet::new();
        if !self
            .options
            .iter()
            .all(|option| labels.insert(option.label.as_str()))
        {
            return Some("option labels must be distinct");
        }
        let recommended = self
            .options
            .iter()
            .filter(|option| option.recommended)
            .count();
        if !self.multiple && recommended > 1 {
            return Some("a question taking one answer recommends at most one option");
        }
        if self.multiple && self.options.is_empty() {
            return Some("a question taking several answers needs options");
        }
        None
    }
}

/// A suspended child's question batch, returned in its agent job's output.
/// Presentation never shortens it
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize, PartialEq, Eq)]
pub struct QuestionOutput {
    #[schemars(transform = skyhook_tools::output::complete)]
    pub questions: Vec<Question>,
}

/// One question's answer: a suggestion's label or free-form text, or, for a question
/// taking several, a list of them; either with a comment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QuestionAnswer {
    Text(String),
    Commented {
        answer: String,
        comment: String,
    },
    Selected(Vec<String>),
    SelectedCommented {
        answers: Vec<String>,
        comment: String,
    },
}

/// Options a person has explicitly picked, in the order picked. Neither a
/// recommendation nor moving focus picks an option.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuestionPicks(IndexSet<usize>);

impl QuestionPicks {
    pub fn only(at: usize) -> Self {
        Self(IndexSet::from([at]))
    }

    pub fn contains(&self, at: usize) -> bool {
        self.0.contains(&at)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn first(&self) -> Option<usize> {
        self.0.first().copied()
    }

    /// Pressing a picked option again takes it back, leaving any written answer.
    pub fn toggle(&mut self, at: usize, multiple: bool) {
        if !self.0.shift_remove(&at) {
            if !multiple {
                self.0.clear();
            }
            self.0.insert(at);
        }
    }

    /// Whether there is an answer to confirm, without constructing the reply.
    pub fn answered(&self, written: &str) -> bool {
        !self.is_empty() || words(written).is_some()
    }
}

fn words(written: &str) -> Option<&str> {
    (!written.trim().is_empty()).then_some(written)
}

/// What a person's own words beside the options they picked are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    /// An answer of their own: in place of the option picked where the question takes one
    /// answer, beside those picked where it takes several.
    Answer,
    /// A comment on what they picked.
    Comment,
}

impl QuestionAnswer {
    /// The answer a person gives `question` by picking the options at `picked` and writing
    /// `written`, which `as_` says is an answer or a comment: the labels picked in the
    /// question's order, the first alone where it takes one answer, and what was written as
    /// it was written, which is an answer wherever nothing is picked; words that are all
    /// space are none. None where nothing is picked or written.
    pub fn chosen(
        question: &Question,
        picked: &QuestionPicks,
        written: &str,
        as_: Written,
    ) -> Option<Self> {
        let mut labels = (question.options.iter().enumerate())
            .filter(|(at, _)| picked.contains(*at))
            .map(|(_, option)| option.label.to_string());
        let written = words(written).map(str::to_owned);
        if !question.multiple {
            return match (labels.next(), written, as_) {
                (None, None, _) => None,
                (Some(label), None, _) => Some(Self::Text(label)),
                (None, Some(text), _) | (Some(_), Some(text), Written::Answer) => {
                    Some(Self::Text(text))
                }
                (Some(answer), Some(comment), Written::Comment) => {
                    Some(Self::Commented { answer, comment })
                }
            };
        }
        let mut answers: Vec<String> = labels.collect();
        match (written, as_) {
            (Some(comment), Written::Comment) if !answers.is_empty() => {
                Some(Self::SelectedCommented { answers, comment })
            }
            (Some(text), _) => {
                answers.push(text);
                Some(Self::Selected(answers))
            }
            (None, _) => (!answers.is_empty()).then_some(Self::Selected(answers)),
        }
    }

    /// `value` as an answer to `question`, when its shape fits the question.
    pub fn parse(question: &Question, value: serde_json::Value) -> Option<Self> {
        let answer = serde_json::from_value::<Self>(value).ok()?;
        let several = matches!(answer, Self::Selected(_) | Self::SelectedCommented { .. });
        (several == question.multiple).then_some(answer)
    }
}

/// A host's answers to one batch, keyed by `Question::header`.
pub type QuestionReply = HashMap<QuestionHeader, QuestionAnswer>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tests::question;
    use serde_json::json;

    fn option(label: &str, recommended: bool) -> QuestionOption {
        QuestionOption {
            label: label.parse().unwrap(),
            description: "Why.".parse().unwrap(),
            recommended,
            preview: None,
        }
    }

    #[test]
    fn headers_are_short_and_not_blank() {
        assert_eq!("  ".parse::<QuestionHeader>(), Err(HeaderError::Blank));
        let longest = "é".repeat(MAX_HEADER);
        assert!(longest.parse::<QuestionHeader>().is_ok());
        let long = format!("{longest}x").parse::<QuestionHeader>();
        assert_eq!(long, Err(HeaderError::Long));
    }

    /// A question taking one answer recommends at most one option; one taking several
    /// may recommend any, but needs options; labels never repeat.
    #[test]
    fn questions_refuse_what_their_answers_cannot_take() {
        let with = |multiple, options| Question {
            multiple,
            options,
            ..question("pick")
        };
        let both = || vec![option("a", true), option("b", true)];
        assert!(with(false, both()).refusal().is_some());
        assert!(with(true, both()).refusal().is_none());
        assert!(with(true, Vec::new()).refusal().is_some());
        assert!(
            with(false, vec![option("a", false), option("a", false)])
                .refusal()
                .is_some()
        );
    }

    /// What a person picked and wrote answers in the question's order, what was written as
    /// it was unless it is all space; a comment needs something picked to comment on, and
    /// words written as an answer join the picks where the question takes several.
    #[test]
    fn what_a_person_chose_answers_in_the_questions_order() {
        let options = vec![option("a", false), option("b", true)];
        let one = Question {
            options: options.clone(),
            ..question("one")
        };
        let several = Question {
            multiple: true,
            options,
            ..question("several")
        };
        let text = |text: &str| Some(QuestionAnswer::Text(text.into()));
        let listed = |labels: &[&str]| labels.iter().map(|label| label.to_string()).collect();
        let cases = [
            (&one, vec![], "  ", Written::Comment, None),
            (
                &one,
                vec![],
                "  later  ",
                Written::Comment,
                text("  later  "),
            ),
            (&one, vec![0, 1], "", Written::Comment, text("b")),
            (&one, vec![1, 1], "mine", Written::Comment, text("mine")),
            (
                &one,
                vec![1],
                "why",
                Written::Comment,
                Some(QuestionAnswer::Commented {
                    answer: "b".into(),
                    comment: "why".into(),
                }),
            ),
            (&one, vec![1], "mine", Written::Answer, text("mine")),
            (&several, vec![], "", Written::Answer, None),
            (&several, vec![0, 0], "", Written::Comment, None),
            (
                &several,
                vec![1, 0],
                "",
                Written::Comment,
                Some(QuestionAnswer::Selected(listed(&["a", "b"]))),
            ),
            (
                &several,
                vec![1, 0],
                "why",
                Written::Comment,
                Some(QuestionAnswer::SelectedCommented {
                    answers: listed(&["a", "b"]),
                    comment: "why".into(),
                }),
            ),
            (
                &several,
                vec![1],
                "mine",
                Written::Answer,
                Some(QuestionAnswer::Selected(listed(&["b", "mine"]))),
            ),
            (
                &several,
                vec![],
                "mine",
                Written::Comment,
                Some(QuestionAnswer::Selected(listed(&["mine"]))),
            ),
        ];
        for (question, presses, written, as_, answer) in cases {
            let mut picked = QuestionPicks::default();
            for at in presses {
                picked.toggle(at, question.multiple);
            }
            assert_eq!(picked.answered(written), answer.is_some());
            assert_eq!(
                QuestionAnswer::chosen(question, &picked, written, as_),
                answer,
                "{picked:?} {written:?} {as_:?}"
            );
        }
    }

    #[test]
    fn answers_take_the_shape_their_question_does() {
        let one = question("one");
        let several = Question {
            multiple: true,
            options: vec![option("a", false)],
            ..question("several")
        };
        let commented = json!({"answer": "a", "comment": "why"});
        let listed = json!({"answers": ["a", "free"], "comment": "why"});
        for (question, fits, misfits) in [
            (
                &one,
                [json!("a"), commented.clone()],
                [json!(["a"]), listed.clone()],
            ),
            (
                &several,
                [json!(["a", "free"]), listed],
                [json!("a"), commented],
            ),
        ] {
            for answer in fits {
                let parsed = QuestionAnswer::parse(question, answer.clone()).unwrap();
                assert_eq!(serde_json::to_value(parsed).unwrap(), answer);
            }
            for answer in misfits {
                assert_eq!(QuestionAnswer::parse(question, answer), None);
            }
        }
        assert_eq!(QuestionAnswer::parse(&one, json!(1)), None);
    }
}
