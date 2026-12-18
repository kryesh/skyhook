//! What a session asks whoever attends it, as its cards show it: an approval's request,
//! what approving its proposed scope would grant, and an agent's questions, the batches
//! one agent asks merged into one card, each batch answered on its own.
use std::collections::BTreeMap;

use serde_json::Value;
use skyhook_display::agent::{Question, QuestionAnswer, QuestionReply, Written};
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::{Asked, PromptId};
use skyhook_display::tool::policy::{
    ApprovalCoverage, ApprovalGrant, AuthorizationRequest, Capability, HostCapabilityDeclaration,
    ResourceId,
};

/// What a permission or a grant is used on, as a card names it after its capability: what
/// it is (a path, an origin, a name), the target it is on other than the root, and whether
/// it is on the session's root, whose machine a card names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct On {
    pub subject: String,
    pub target: Option<String>,
    pub root: bool,
}

impl On {
    fn of(resource: &ResourceId) -> Self {
        let described = resource.described();
        let root = match resource {
            ResourceId::Workspace { target, .. }
            | ResourceId::Path { target, .. }
            | ResourceId::Network { target, .. } => target.name().is_none(),
            ResourceId::Route { .. } | ResourceId::Session { .. } | ResourceId::Mcp { .. } => false,
        };
        Self {
            subject: described.subject,
            target: described.target.map(ToString::to_string),
            root,
        }
    }
}

/// One permission an approval asks for, as its card states it: the capability's title,
/// what it is used on, and whether that is outside the session's workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Permission {
    pub title: String,
    pub on: On,
    pub outside: bool,
}

/// An approval as its card shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approval {
    pub permissions: Vec<Permission>,
    pub tool: String,
    pub arguments: Value,
    /// What approving its proposed scope would grant, every grant of it; none where it
    /// proposes none.
    pub scope: Vec<Grant>,
}

/// A grant as a person reads it: what it lets an agent do, on what, and whether
/// everything under that too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    /// The words before what it is on: a verb of the capability's, else its title.
    pub verb: String,
    pub on: On,
    pub under: bool,
}

impl Approval {
    pub fn of(request: &AuthorizationRequest, declared: &[HostCapabilityDeclaration]) -> Self {
        let permissions = (request.permissions.iter())
            .map(|permission| Permission {
                title: permission.capability.title(declared).to_owned(),
                on: On::of(&permission.resource),
                outside: matches!(permission.resource, ResourceId::Path { .. }),
            })
            .collect();
        let scope = (request.proposed_grants())
            .map(|grant| Grant::of(&grant, declared))
            .collect();
        Self {
            permissions,
            tool: request.tool.clone(),
            arguments: request.arguments.clone(),
            scope,
        }
    }
}

impl Grant {
    pub fn of(grant: &ApprovalGrant, declared: &[HostCapabilityDeclaration]) -> Self {
        let verb = match grant.capability {
            Capability::Read => "Reads from".to_owned(),
            Capability::Write => "Writes to".to_owned(),
            Capability::Exec => "Runs commands in".to_owned(),
            Capability::Network => "Connects to".to_owned(),
            ref capability => format!("{}:", capability.title(declared)),
        };
        Self {
            verb,
            on: On::of(&grant.resource),
            under: grant.coverage == ApprovalCoverage::Descendants,
        }
    }
}

/// What allowing without asking allows now, a line each: each sentence once, naming the
/// agent that asks it where more than one agent asks.
pub fn waiting(asked: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    let mut lines: Vec<(String, String)> = Vec::new();
    for line in asked {
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    let agents = lines
        .iter()
        .map(|(from, _)| from)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    (lines.into_iter())
        .map(|(from, sentence)| match agents > 1 {
            true => format!("{sentence}, from {from}"),
            false => sentence,
        })
        .collect()
}

/// An answer as its review says it: what was written or chosen, then any comment on it.
pub fn said(answer: &QuestionAnswer) -> String {
    match answer {
        QuestionAnswer::Text(text) => text.clone(),
        QuestionAnswer::Commented { answer, comment } => format!("{answer} · {comment}"),
        QuestionAnswer::Selected(answers) => answers.join(", "),
        QuestionAnswer::SelectedCommented { answers, comment } => {
            format!("{} · {comment}", answers.join(", "))
        }
    }
}

/// The approvals the session asks, in the order asked.
pub fn approvals<'a>(
    prompts: impl IntoIterator<Item = (&'a PromptId, &'a Asked)>,
) -> Vec<(PromptId, &'a AuthorizationRequest)> {
    (prompts.into_iter())
        .filter_map(|(id, asked)| match asked {
            Asked::Approval(request) => Some((*id, request)),
            Asked::Questions { .. } => None,
        })
        .collect()
}

/// One batch of questions an agent asked, which is answered on its own.
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub prompt: PromptId,
    pub questions: Vec<Question>,
}

/// The questions one agent asks, every batch of its in the order asked.
#[derive(Clone, Debug, PartialEq)]
pub struct Questions {
    pub agent: AgentId,
    pub batches: Vec<Batch>,
}

impl Questions {
    /// How many questions it asks.
    pub fn count(&self) -> usize {
        self.batches.iter().map(|batch| batch.questions.len()).sum()
    }

    /// Every question, with the batch it is of.
    pub fn each(&self) -> impl Iterator<Item = (PromptId, &Question)> {
        (self.batches.iter()).flat_map(|batch| {
            batch
                .questions
                .iter()
                .map(|question| (batch.prompt, question))
        })
    }

    /// The answers of each batch every question of which `answers` holds, as the session
    /// takes them: one reply a batch.
    pub fn replies(&self, answers: &Answers) -> Vec<(PromptId, QuestionReply)> {
        (self.batches.iter())
            .filter_map(|batch| {
                let reply = (batch.questions.iter())
                    .map(|question| {
                        let answer = answers.get(&(batch.prompt, question.header.to_string()))?;
                        Some((question.header.clone(), answer.reply(question)?))
                    })
                    .collect::<Option<QuestionReply>>()?;
                Some((batch.prompt, reply))
            })
            .collect()
    }
}

/// The questions the session asks, each agent's batches merged, agents in the order they
/// first asked.
pub fn questions<'a>(
    prompts: impl IntoIterator<Item = (&'a PromptId, &'a Asked)>,
) -> Vec<Questions> {
    let mut merged: Vec<Questions> = Vec::new();
    for (prompt, asked) in prompts {
        let Asked::Questions {
            questions, agent, ..
        } = asked
        else {
            continue;
        };
        let batch = Batch {
            prompt: *prompt,
            questions: questions.clone(),
        };
        match merged.iter_mut().find(|held| held.agent == *agent) {
            Some(held) => held.batches.push(batch),
            None => merged.push(Questions {
                agent: agent.clone(),
                batches: vec![batch],
            }),
        }
    }
    merged
}

/// What a person chose of a question: the options picked by their place, and what they
/// wrote, an answer of their own or a comment on what they picked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Chosen {
    pub picked: Vec<usize>,
    pub written: String,
}

/// What was chosen of each question, by its batch and header.
pub type Answers = BTreeMap<(PromptId, String), Chosen>;

impl Chosen {
    /// The answer it gives `question`, what was written commenting on what is picked.
    pub fn reply(&self, question: &Question) -> Option<QuestionAnswer> {
        QuestionAnswer::chosen(question, &self.picked, &self.written, Written::Comment)
    }

    /// Press the option at `at`: one picked is taken back, so with nothing picked what is
    /// written is the answer; another is picked beside those picked where the question
    /// takes several answers (`multiple`), else in their place.
    pub fn press(&mut self, at: usize, multiple: bool) {
        match self.picked.contains(&at) {
            true => self.picked.retain(|picked| *picked != at),
            false if multiple => self.picked.push(at),
            false => self.picked = vec![at],
        }
    }

    /// What it is before a person chooses anything of `question`: its recommended
    /// option, or its first where it takes one answer.
    pub fn preset(question: &Question) -> Self {
        let recommended = question
            .options
            .iter()
            .position(|option| option.recommended);
        let first = (!question.multiple && !question.options.is_empty()).then_some(0);
        Self {
            picked: recommended.or(first).into_iter().collect(),
            written: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skyhook_display::agent::{QuestionHeader, QuestionOption};
    use skyhook_display::identity::SessionId;
    use std::sync::Arc;

    fn header(header: &str) -> QuestionHeader {
        header.parse().unwrap()
    }

    fn question(header: &str, labels: &[&str], multiple: bool) -> Question {
        Question {
            header: header.parse().unwrap(),
            prompt: "Which?".parse().unwrap(),
            options: (labels.iter())
                .map(|label| QuestionOption {
                    label: label.parse().unwrap(),
                    description: "Why.".parse().unwrap(),
                    recommended: *label == "b",
                    preview: None,
                })
                .collect(),
            multiple,
        }
    }

    /// What allowing without asking allows is each sentence once, naming its agent where
    /// more than one agent asks.
    #[test]
    fn what_waits_is_said_once_and_by_whom_where_several_ask() {
        let asked = |pairs: &[(&str, &str)]| {
            waiting(
                pairs
                    .iter()
                    .map(|(from, said)| ((*from).to_owned(), (*said).to_owned())),
            )
        };
        assert_eq!(
            asked(&[
                ("root", "Run commands: in /w"),
                ("root", "Run commands: in /w")
            ]),
            ["Run commands: in /w"]
        );
        let two = asked(&[
            ("root", "Run commands: in /w"),
            ("probe", "Run commands: in /w"),
        ]);
        assert_eq!(
            two,
            [
                "Run commands: in /w, from root",
                "Run commands: in /w, from probe"
            ]
        );
    }

    /// A grant says what it lets an agent do by its capability's verb, or its title where
    /// the capability has none, and whether everything under it is covered too.
    #[test]
    fn a_grant_reads_by_its_capabilitys_verb_or_title() {
        let grant = |capability, resource, coverage| {
            let grant = ApprovalGrant {
                capability,
                resource,
                coverage,
            };
            let said = Grant::of(&grant, &[]);
            (said.verb, said.on.subject, said.under)
        };
        let run = grant(
            Capability::Exec,
            ResourceId::session("build"),
            ApprovalCoverage::Descendants,
        );
        let used = grant(
            Capability::Mcp,
            ResourceId::mcp("search", "query"),
            ApprovalCoverage::Exact,
        );
        assert_eq!(
            run,
            ("Runs commands in".to_owned(), "build".to_owned(), true)
        );
        let verbs = [Capability::Read, Capability::Write, Capability::Network].map(|capability| {
            grant(
                capability,
                ResourceId::session("x"),
                ApprovalCoverage::Exact,
            )
            .0
        });
        assert_eq!(verbs, ["Reads from", "Writes to", "Connects to"]);
        assert_eq!(
            used,
            (
                "Use MCP tools:".to_owned(),
                "search/query".to_owned(),
                false
            )
        );
    }

    /// An approval's scope is every grant it proposes, as approving it grants them all; a
    /// permission proposing none adds none.
    #[test]
    fn an_approvals_scope_is_every_grant_it_proposes() {
        use skyhook_display::tool::policy::PermissionUse;
        let session = SessionId::from_bytes([1; 16]);
        let request = AuthorizationRequest {
            agent: AgentId::root(session),
            job: skyhook_base::job::JobId::new(1).unwrap(),
            parent: None,
            tool: "write".into(),
            permissions: vec![
                PermissionUse::exact(Capability::Read, ResourceId::session("source")),
                PermissionUse::new(Capability::Exec, ResourceId::session("asked")),
                PermissionUse::descendants(Capability::Write, ResourceId::session("out")),
            ],
            arguments: Value::Null,
        };
        let scope: Vec<_> = (Approval::of(&request, &[]).scope.into_iter())
            .map(|grant| (grant.verb, grant.on.subject, grant.under))
            .collect();
        assert_eq!(
            scope,
            [
                ("Reads from".to_owned(), "source".to_owned(), false),
                ("Writes to".to_owned(), "out".to_owned(), true),
            ]
        );
    }

    /// The batches one agent asks merge into one card in the order asked, another agent's
    /// apart; a batch is answered once each of its questions is, by itself, and its review
    /// says what was chosen and the comment on it. An option pressed again is taken back.
    #[test]
    fn one_agents_batches_merge_and_each_is_answered_alone() {
        let session = SessionId::from_bytes([1; 16]);
        let (root, child) = (AgentId::root(session), AgentId::root(session).child(1));
        let asked = |agent: &AgentId, questions| {
            Arc::new(Asked::Questions {
                questions,
                agent: agent.clone(),
                background: false,
            })
        };
        let prompts = [
            (
                PromptId(1),
                asked(
                    &root,
                    vec![
                        question("Build", &["a", "b"], false),
                        question("Roll", &["x"], false),
                    ],
                ),
            ),
            (
                PromptId(2),
                asked(&child, vec![question("Lag", &["y"], false)]),
            ),
            (
                PromptId(3),
                asked(&root, vec![question("Pick", &["a", "b"], true)]),
            ),
        ];
        let merged = questions(prompts.iter().map(|(id, asked)| (id, &**asked)));
        let shape: Vec<_> = (merged.iter())
            .map(|card| (card.agent.clone(), card.count(), card.batches.len()))
            .collect();
        assert_eq!(shape, [(root.clone(), 3, 2), (child, 1, 1)]);
        let card = &merged[0];
        let mut answers = Answers::new();
        let preset = |header: &str| {
            let (_, question) = card
                .each()
                .find(|(_, q)| q.header.as_str() == header)
                .unwrap();
            Chosen::preset(question)
        };
        answers.insert((PromptId(1), "Build".into()), preset("Build"));
        assert_eq!(card.replies(&answers), [], "a batch half answered");
        // The option preset is pressed again, taken back, so what is written is the answer.
        let mut roll = preset("Roll");
        roll.press(0, false);
        roll.written = "  my own  ".into();
        answers.insert((PromptId(1), "Roll".into()), roll);
        let mut pick = preset("Pick");
        for at in [0, 1, 1] {
            pick.press(at, true);
        }
        pick.written = "both".into();
        answers.insert((PromptId(3), "Pick".into()), pick);
        let replies = card.replies(&answers);
        let build = &replies[0].1[&header("Build")];
        let roll = &replies[0].1[&header("Roll")];
        let pick = &replies[1].1[&header("Pick")];
        assert_eq!(
            (replies[0].0, build, roll),
            (
                PromptId(1),
                &QuestionAnswer::Text("b".into()),
                &QuestionAnswer::Text("  my own  ".into())
            )
        );
        let both = QuestionAnswer::SelectedCommented {
            answers: vec!["a".into(), "b".into()],
            comment: "both".into(),
        };
        assert_eq!((replies[1].0, pick), (PromptId(3), &both));
        assert_eq!(said(&both), "a, b · both");
    }
}
