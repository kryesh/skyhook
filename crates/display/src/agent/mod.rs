//! What an agent asks whoever attends its session, and the rows of its queue.
mod interaction;

pub use interaction::{
    HeaderError, MAX_HEADER, Question, QuestionAnswer, QuestionHeader, QuestionOption,
    QuestionOutput, QuestionPicks, QuestionReply, Written,
};

/// A queued message's name, which no other the loaded session queued has: each
/// names a later row than the last.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct RowId(pub u64);

/// What a caller had seen of the session when the prompts it queues were written,
/// by which the session tells a new prompt from input written behind a stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Seen {
    /// It had folded the session's observation through this revision.
    At(u64),
    /// Wait with whatever a stop holds, regardless of revision.
    Held,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::Question;

    /// A question titled `header` without options.
    pub(crate) fn question(header: &str) -> Question {
        Question {
            header: header.parse().unwrap(),
            prompt: "Question?".parse().unwrap(),
            options: Vec::new(),
            multiple: false,
        }
    }
}
