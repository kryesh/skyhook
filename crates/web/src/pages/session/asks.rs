//! What the session asks, a card at a time: the approvals, then each agent's questions. A
//! card is drawn once for what it asks (an approval by its prompt, questions by the agent
//! that asks them), so a person typing in it keeps their place as more arrives; and what
//! they chose or typed is held with the screen, so a new observation loses none of it.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use skyhook_display::Answer;
use skyhook_display::Site;
use skyhook_display::agent::QuestionReply;
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::{ApprovalReply, DenyReason, PromptAnswer, PromptId};

use crate::components::{ApprovalCard, Approve, QuestionCard, Sheet, narrow};
use crate::conversation::asking::{self, Answers, Approval, Questions};
use crate::pages::shell::Held;

use super::Shown;
use super::state::Live;
use super::state::Told;

/// What a person chose and typed of what the session asks, held with the screen.
#[derive(Clone, Copy)]
pub struct Asks {
    /// Reasons stay with their approvals while stepping between them.
    reasons: RwSignal<HashMap<PromptId, String>>,
    /// The place of the approval shown among those asked.
    pub at: RwSignal<usize>,
    /// Questions dismissed until Needs you is pressed.
    pub hidden: RwSignal<HashSet<PromptId>>,
    pub answers: RwSignal<Answers>,
    /// The question shown of the card shown, and whether its answers are reviewed.
    pub question: RwSignal<usize>,
    pub reviewing: RwSignal<bool>,
    /// The prompts whose answers are out, which take no other until they come back.
    pub answering: RwSignal<HashSet<PromptId>>,
    /// Why each prompt's answer was refused, which its own card says.
    pub refusals: RwSignal<HashMap<PromptId, String>>,
    /// Whether the cards (the sheet on a phone) are open.
    raised: RwSignal<bool>,
}

/// The refusal of the answer to `prompt`, kept with it.
#[derive(Clone, Copy)]
struct Refusal {
    asks: Asks,
    prompt: PromptId,
}

impl Told for Refusal {
    fn tell(&self, refused: Option<String>) {
        self.asks.refusals.try_update(|refusals| match refused {
            Some(refused) => drop(refusals.insert(self.prompt, refused)),
            None => drop(refusals.remove(&self.prompt)),
        });
    }
}

impl Asks {
    pub fn expanded(self) -> bool {
        self.raised.get() && self.hidden.with(HashSet::is_empty)
    }

    /// Needs you brings back dismissed questions too, not just the visible card.
    pub fn toggle(self) {
        let open = !untrack(|| self.expanded());
        self.hidden.update(HashSet::clear);
        self.raised.set(open);
    }

    /// Why the answer to `prompt` was refused, while it was.
    fn refused(self, prompt: PromptId) -> Signal<Option<String>> {
        Signal::derive(move || {
            self.refusals
                .with(|refusals| refusals.get(&prompt).cloned())
        })
    }

    /// Whether the answer to any of `prompts` is out.
    fn busy(self, prompts: impl Fn() -> Vec<PromptId> + Send + Sync + 'static) -> Signal<bool> {
        Signal::derive(move || {
            let prompts = prompts();
            self.answering
                .with(|out| prompts.iter().any(|prompt| out.contains(prompt)))
        })
    }
}

impl Asks {
    pub fn new() -> Self {
        Self {
            reasons: RwSignal::new(HashMap::new()),
            at: RwSignal::new(0),
            hidden: RwSignal::new(HashSet::new()),
            answers: RwSignal::new(Answers::new()),
            question: RwSignal::new(0),
            reviewing: RwSignal::new(false),
            answering: RwSignal::new(HashSet::new()),
            refusals: RwSignal::new(HashMap::new()),
            raised: RwSignal::new(true),
        }
    }
}

/// What needs attention, and the first question card not dismissed for now.
#[derive(Clone, Copy)]
pub struct Pending {
    /// Includes dismissed questions and prompts put aside.
    pub any: Memo<bool>,
    approvals: Memo<Vec<(PromptId, AgentId, Approval)>>,
    card: Memo<Option<Questions>>,
}

impl Pending {
    pub fn of(live: Live, asks: Asks) -> Self {
        crate::page::protect(move || {
            asks.reasons
                .with(|all| all.values().any(|text| !text.is_empty()))
                || asks.answers.with(|all| {
                    all.values()
                        .any(|answer| !answer.written.is_empty() || !answer.picked.is_empty())
                })
        });
        let any = Memo::new(move |_| {
            live.snapshot.with(|snapshot| {
                snapshot
                    .as_ref()
                    .is_some_and(|s| !s.views.prompts.is_empty())
            })
        });
        // A fresh round of prompts opens even if the last one was put aside.
        Effect::new(move |_| {
            if !any.get() {
                asks.hidden.update(HashSet::clear);
                asks.answers.update(Answers::clear);
                asks.reasons.update(HashMap::clear);
                asks.refusals.update(HashMap::clear);
                asks.raised.set(true);
                asks.at.set(0);
                asks.question.set(0);
                asks.reviewing.set(false);
            }
        });
        let approvals = Memo::new(move |_| {
            let declared = live.facts.with(|facts| {
                let facts = facts.as_ref();
                facts
                    .map(|facts| facts.catalog.profile.capabilities.clone())
                    .unwrap_or_default()
            });
            live.snapshot.with(|snapshot| {
                let Some(snapshot) = snapshot else {
                    return Vec::new();
                };
                let prompts = snapshot
                    .views
                    .prompts
                    .iter()
                    .map(|(id, asked)| (id, &**asked));
                (asking::approvals(prompts).into_iter())
                    .map(|(id, request)| {
                        let mut approval = Approval::of(request, &declared);
                        // The call as the agent made it, as its job holds it.
                        if let Some(job) = snapshot.jobs.get(&request.job) {
                            approval.arguments = job.spec.arguments.clone();
                        }
                        (id, request.agent.clone(), approval)
                    })
                    .collect::<Vec<_>>()
            })
        });
        let card = Memo::new(move |_| {
            live.snapshot.with(|snapshot| {
                let prompts = snapshot
                    .as_ref()?
                    .views
                    .prompts
                    .iter()
                    .map(|(id, asked)| (id, &**asked));
                asks.hidden.with(|hidden| {
                    asking::questions(prompts).into_iter().find(|card| {
                        card.batches
                            .iter()
                            .any(|batch| !hidden.contains(&batch.prompt))
                    })
                })
            })
        });
        // The card can change while the sheet or inline controls are closed. Keep
        // the same position when dismissed and reopened, not for a new batch.
        Effect::new(move |before: Option<Option<PromptId>>| {
            let Some(first) = card.with(|card| Some(card.as_ref()?.batches.first()?.prompt)) else {
                return before.flatten();
            };
            if before.flatten() != Some(first) {
                asks.question.set(0);
                asks.reviewing.set(false);
            }
            Some(first)
        });
        Self {
            any,
            approvals,
            card,
        }
    }

    /// The heading of the card shown first, an approval's before questions', while any is.
    fn first(self) -> Option<&'static str> {
        match () {
            () if !self.approvals.with(Vec::is_empty) => Some("approval-title"),
            () if self.card.with(Option::is_some) => Some("question-title"),
            () => None,
        }
    }
}

#[component]
fn SessionAsks() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let asks = shown.asks;
    let held = expect_context::<Held>();
    let live = shown.live;
    let Pending {
        approvals, card, ..
    } = shown.pending;
    let index = Memo::new(move |_| {
        let total = approvals.with(Vec::len);
        asks.at.get().min(total.saturating_sub(1))
    });
    let position = Signal::derive(move || (index.get() + 1, approvals.with(Vec::len)));
    // The approval shown, by its prompt.
    let current =
        Memo::new(move |_| approvals.with(|all| all.get(index.get()).map(|(id, ..)| *id)));
    let machine = Memo::new(move |_| {
        held.shown(|row| match &row.site {
            Site::Machine { name, .. } => name.clone(),
            Site::Client { name, .. } => Some(name.clone()),
            _ => None,
        })
        .flatten()
    });
    // What was chosen and typed for an answer goes once the session takes it, and stays
    // where it is refused or cannot be sent. An answer out takes no second press.
    let answer = move |prompt: PromptId, answer: PromptAnswer, taken: Box<dyn FnOnce()>| {
        if !asks
            .answering
            .try_update(|out| out.insert(prompt))
            .unwrap_or(false)
        {
            return;
        }
        let refused = Refusal { asks, prompt };
        live.call(Answer { prompt, answer }, refused, move |reply| {
            asks.answering.try_update(|out| out.remove(&prompt));
            if reply.is_some() {
                taken();
            }
        });
    };
    let step = Callback::new(move |forward: bool| {
        let total = approvals.with_untracked(Vec::len).max(1);
        let at = index.get_untracked();
        asks.at.set(match forward {
            true => (at + 1) % total,
            false => (at + total - 1) % total,
        });
    });
    let approval = move || {
        let prompt = current.get()?;
        let (_, agent, approval) =
            approvals.with_untracked(|all| all.get(index.get_untracked()).cloned())?;
        let reason = Signal::derive(move || {
            asks.reasons
                .with(|all| all.get(&prompt).cloned().unwrap_or_default())
        });
        let on_answer = Callback::new(move |approve: Approve| {
            let reply = match approve {
                Approve::Once => ApprovalReply::Allow,
                Approve::Scope => ApprovalReply::Grant,
                Approve::Deny => {
                    let typed = reason.get_untracked();
                    let reason = match typed.trim().is_empty() {
                        true => None,
                        false => match typed.parse::<DenyReason>() {
                            Ok(reason) => Some(reason),
                            Err(error) => {
                                Refusal { asks, prompt }
                                    .tell(Some(capitalised(&error.to_string())));
                                return;
                            }
                        },
                    };
                    ApprovalReply::Deny { reason }
                }
            };
            let taken = move || drop(asks.reasons.try_update(|all| all.remove(&prompt)));
            answer(prompt, PromptAnswer::Approval(reply), Box::new(taken));
        });
        Some(view! {
            <div class="session-card">
                <ApprovalCard
                    approval=approval
                    from=untrack(|| live.name(&agent))
                    machine=machine
                    position=position
                    compact=shown.chat.get()
                    reason=reason
                    on_reason=move |text| asks.reasons.update(|all| { all.insert(prompt, text); })
                    refused=asks.refused(prompt)
                    busy=asks.busy(move || vec![prompt])
                    on_answer=on_answer
                    on_step=step
                />
            </div>
        })
    };
    // The agent whose questions are shown: its card is drawn once, its batches as they are.
    let asker = Memo::new(move |_| card.with(|card| Some(card.as_ref()?.agent.clone())));
    let send = Callback::new(move |()| {
        let replies: Vec<(PromptId, QuestionReply)> = card.with_untracked(|card| {
            let Some(card) = card else {
                return Vec::new();
            };
            asks.answers.with_untracked(|answers| card.replies(answers))
        });
        for (prompt, reply) in replies {
            let taken = move || {
                asks.answers
                    .try_update(|answers| answers.retain(|(held, _), _| *held != prompt));
                asks.question.try_set(0);
                asks.reviewing.try_set(false);
            };
            answer(prompt, PromptAnswer::Questions(reply), Box::new(taken));
        }
    });
    let dismiss = Callback::new(move |()| {
        let prompts: Vec<_> = card.with_untracked(|card| {
            (card.iter().flat_map(|card| &card.batches))
                .map(|batch| batch.prompt)
                .collect()
        });
        asks.hidden.update(|hidden| hidden.extend(prompts));
    });
    let questions = move || {
        let agent = asker.get()?;
        let from = untrack(|| live.name(&agent));
        // The card's prompts, whose refusal it says and whose answers out it waits for.
        let prompts = move || {
            card.with(|card| {
                (card.iter().flat_map(|card| &card.batches))
                    .map(|batch| batch.prompt)
                    .collect::<Vec<_>>()
            })
        };
        let refused = Signal::derive(move || {
            let prompts = prompts();
            asks.refusals.with(|refusals| {
                prompts
                    .iter()
                    .find_map(|prompt| refusals.get(prompt).cloned())
            })
        });
        let questions = Signal::derive(move || {
            card.get().unwrap_or_else(|| Questions {
                agent: agent.clone(),
                batches: Vec::new(),
            })
        });
        Some(view! {
            <div class="session-card">
                <QuestionCard
                    questions=questions
                    from=from
                    answers=asks.answers
                    at=asks.question
                    reviewing=asks.reviewing
                    refused=refused
                    busy=asks.busy(prompts)
                    on_send=send
                    on_dismiss=dismiss
                />
            </div>
        })
    };
    view! {
        {approval}
        {questions}
    }
}

/// What the session asks, on a phone: in a sheet over its screen, ending in the session that
/// needs a person after it; put aside by a press on the screen it dims.
#[component]
pub fn PromptSheet() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let held = expect_context::<Held>();
    let (asks, pending) = (shown.asks, shown.pending);
    // The server lists only sessions that need a person.
    let needing = held.lines(held.needs);
    let next = Signal::derive(move || {
        needing.with(|lines| {
            lines
                .iter()
                .find(|line| line.detail.id != shown.detail.id)
                .cloned()
        })
    });
    let aside = Callback::new(move |()| asks.raised.set(false));
    let first = Memo::new(move |_| pending.first());
    move || {
        asks.raised
            .get()
            .then(|| first.get())
            .flatten()
            .map(|labelled| {
                view! {
                    <Sheet labelled=labelled next=next now=held.now on_close=Some(aside)>
                        <div class="session-sheet"><SessionAsks/></div>
                    </Sheet>
                }
            })
    }
}

/// Wide screens show the cards in place, never under the phone sheet.
#[component]
pub fn InlineAsks() -> impl IntoView {
    let shown = expect_context::<Shown>();
    let phone = narrow();
    move || {
        (!phone.get() && shown.asks.raised.get()).then(|| {
            view! {
                <div class="session-asks"><SessionAsks/></div>
            }
        })
    }
}

/// `text` with its first letter in capitals, as a line under a field says it.
fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}
