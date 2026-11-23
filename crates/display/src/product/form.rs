//! A product's scope form: settings for a new session, kept above its conversation
//! while the first message is written and sent with it.
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeForm {
    pub title: String,
    pub fields: Vec<Field>,
    /// Sent as the first message when the draft is submitted without text.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    /// The label beside the value.
    pub name: String,
    /// One line of help, shown while the field has the keys.
    pub prompt: String,
    pub kind: FieldKind,
}

/// A field and its default value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldKind {
    Choice(Choice),
    Integer {
        value: u16,
        range: RangeInclusive<u16>,
    },
}

/// Options with one of them selected: never empty, the selection always one of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Unchecked")]
pub struct Choice {
    options: Vec<String>,
    selected: usize,
}

#[derive(Deserialize)]
struct Unchecked {
    options: Vec<String>,
    selected: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("option {selected} is none of a choice's {options} options")]
pub struct NoSuchOption {
    selected: usize,
    options: usize,
}

impl TryFrom<Unchecked> for Choice {
    type Error = NoSuchOption;

    fn try_from(unchecked: Unchecked) -> Result<Self, NoSuchOption> {
        let Unchecked { options, selected } = unchecked;
        let held = options.len();
        Self::new(options, selected).ok_or(NoSuchOption {
            selected,
            options: held,
        })
    }
}

impl Choice {
    /// `None` without options or when `selected` is not one of them.
    pub fn new(options: Vec<String>, selected: usize) -> Option<Self> {
        (selected < options.len()).then_some(Self { options, selected })
    }

    pub fn options(&self) -> &[String] {
        &self.options
    }

    pub fn selected(&self) -> usize {
        self.selected
    }
}

/// One field's answer, at the field's position in the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldValue {
    Choice(usize),
    Integer(u16),
}

/// Every field's value, in form order.
pub type ScopeReply = Vec<FieldValue>;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Mismatch {
    #[error("the product asks for no scope, and was sent one")]
    Unasked,
    #[error("the scope form has {fields} fields, and {answered} were answered")]
    Count { fields: usize, answered: usize },
    #[error("the scope form's field `{0}` does not offer the answer it was sent")]
    Field(String),
}

impl ScopeForm {
    /// The reply answering every field with the value the form holds.
    pub fn reply(&self) -> ScopeReply {
        let value = |field: &Field| match &field.kind {
            FieldKind::Choice(choice) => FieldValue::Choice(choice.selected),
            FieldKind::Integer { value, .. } => FieldValue::Integer(*value),
        };
        self.fields.iter().map(value).collect()
    }

    /// Whether `reply` answers every field of the form, in order, with an answer the
    /// field offers.
    pub fn admit(&self, reply: &ScopeReply) -> Result<(), Mismatch> {
        if reply.len() != self.fields.len() {
            return Err(Mismatch::Count {
                fields: self.fields.len(),
                answered: reply.len(),
            });
        }
        let mut answered = self.fields.iter().zip(reply);
        match answered.find(|(field, value)| !field.kind.admits(**value)) {
            Some((field, _)) => Err(Mismatch::Field(field.name.clone())),
            None => Ok(()),
        }
    }
}

impl FieldKind {
    /// Whether `value` is an answer the field offers: one of its options, or a number
    /// in its range.
    pub fn admits(&self, value: FieldValue) -> bool {
        match (self, value) {
            (Self::Choice(choice), FieldValue::Choice(index)) => index < choice.options.len(),
            (Self::Integer { range, .. }, FieldValue::Integer(value)) => range.contains(&value),
            (Self::Choice(_), FieldValue::Integer(_))
            | (Self::Integer { .. }, FieldValue::Choice(_)) => false,
        }
    }
}

impl FieldValue {
    pub fn integer(self) -> Option<u16> {
        match self {
            Self::Integer(value) => Some(value),
            Self::Choice(_) => None,
        }
    }

    pub fn choice(self) -> Option<usize> {
        match self {
            Self::Choice(index) => Some(index),
            Self::Integer(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode, encode};

    /// A choice another process sends is one only if its selection is among its
    /// options, as one this process makes is.
    #[test]
    fn a_choice_crosses_only_with_its_selection_among_its_options() {
        let choice = Choice::new(vec!["low".into(), "high".into()], 1).unwrap();
        assert_eq!(decode::<Choice>(&encode(&choice).unwrap()).unwrap(), choice);
        #[derive(Serialize)]
        struct Beyond {
            options: [&'static str; 1],
            selected: usize,
        }
        let beyond = Beyond {
            options: ["low"],
            selected: 1,
        };
        assert!(decode::<Choice>(&encode(&beyond).unwrap()).is_err());
    }
}
