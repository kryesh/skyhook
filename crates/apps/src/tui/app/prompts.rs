use super::{App, Pane, Work};
use crate::tui::editor::{EditOutcome, Editor, TextField};
use crate::tui::viewport::Viewport;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
use skyhook_display::Answer;
use skyhook_display::agent::{Question, QuestionAnswer, QuestionReply, Written};
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::{ApprovalReply, Asked, Dismissed, PromptAnswer, PromptId};
use skyhook_display::tool::policy::AuthorizationRequest;
use std::sync::Arc;

/// Editor and view travel with their prompt (and with each question page).
#[derive(Default)]
pub struct PromptInput {
    pub editor: Editor,
    pub choice: usize,
    pub body: Viewport,
    pub options: Viewport,
    /// Set by manual option scrolling; otherwise rendering reveals the choice.
    pub options_scrolled: bool,
}
impl PromptInput {
    fn reset_view(&mut self) {
        self.body.top = 0;
        self.options.top = 0;
        self.options_scrolled = false;
    }
}

/// How a confirmed answer reads on the review page.
fn summary(answer: &QuestionAnswer) -> String {
    match answer {
        QuestionAnswer::Text(text) => text.clone(),
        QuestionAnswer::Commented { answer, comment } => format!("{answer} — {comment}"),
        QuestionAnswer::Selected(answers) => answers.join(", "),
        QuestionAnswer::SelectedCommented { answers, comment } => {
            format!("{} — {comment}", answers.join(", "))
        }
    }
}

struct QuestionDraft {
    question: Question,
    input: PromptInput,
    /// Which options a question taking several has ticked, by index.
    ticked: Vec<bool>,
    answer: Option<QuestionAnswer>,
}

impl QuestionDraft {
    /// A page with nothing chosen yet: a recommendation is only tagged.
    fn new(question: Question) -> Self {
        Self {
            input: PromptInput::default(),
            ticked: vec![false; question.options.len()],
            answer: None,
            question,
        }
    }

    fn page(&self) -> QuestionPage<'_> {
        QuestionPage::Question(&self.question, &self.input, &self.ticked)
    }

    /// The answer the page gives `question` as it stands: the focused suggestion, or for a
    /// question taking several the ticked ones, and the written text. Text typed while a
    /// suggestion is focused comments on what is picked; typed on the last choice it is an
    /// answer.
    fn answer(&self) -> Option<QuestionAnswer> {
        let question = &self.question;
        let focused = self.input.choice < question.options.len();
        let picked: Vec<usize> = match question.multiple {
            true => (self.ticked.iter().enumerate())
                .filter_map(|(at, ticked)| ticked.then_some(at))
                .collect(),
            false => focused.then_some(self.input.choice).into_iter().collect(),
        };
        let written = match focused {
            true => Written::Comment,
            false => Written::Answer,
        };
        QuestionAnswer::chosen(question, &picked, self.input.editor.text(), written)
    }
}

struct Batch {
    drafts: Vec<QuestionDraft>,
    /// The review page follows the last question.
    index: usize,
    review: PromptInput,
    editing: bool,
}
impl Batch {
    fn current(&self) -> Option<&QuestionDraft> {
        self.drafts.get(self.index)
    }
    fn page(&self) -> QuestionPage<'_> {
        if let Some(draft) = self.current() {
            return draft.page();
        }
        let lines = self.drafts.iter().map(|draft| {
            let answer = draft
                .answer
                .as_ref()
                .map_or_else(|| "*unanswered*".to_owned(), summary);
            format!("- **{}**: {answer}", draft.question.header)
        });
        QuestionPage::Review(format!(
            "Review answers\n\n{}",
            lines.collect::<Vec<_>>().join("\n")
        ))
    }
    fn input_mut(&mut self) -> &mut PromptInput {
        self.drafts
            .get_mut(self.index)
            .map_or(&mut self.review, |draft| &mut draft.input)
    }
    fn select(&mut self, index: usize) {
        if index > self.drafts.len() || index == self.index {
            return;
        }
        self.index = index;
        if self.current().is_none() {
            self.review.choice = 0;
        }
        self.editing = false;
        self.input_mut().reset_view();
    }
    fn missing(&self) -> Option<usize> {
        self.drafts.iter().position(|draft| draft.answer.is_none())
    }
    /// Confirm this page. A single question submits at once; several go through review.
    fn confirm(&mut self) -> Option<QuestionReply> {
        if let Some(draft) = self.drafts.get_mut(self.index) {
            draft.answer = Some(draft.answer()?);
            let count = self.drafts.len();
            if count > 1 {
                let next = if self.index + 1 < count {
                    self.index + 1
                } else {
                    self.missing().unwrap_or(count)
                };
                self.select(next);
                return None;
            }
        } else {
            let next = match REVIEW_ITEMS.get(self.review.choice)?.0 {
                ReviewAction::Review => Some(0),
                ReviewAction::Submit => self.missing(),
            };
            if let Some(index) = next {
                self.select(index);
                return None;
            }
        }
        self.drafts
            .iter_mut()
            .map(|draft| Some((draft.question.header.clone(), draft.answer.take()?)))
            .collect()
    }
}

/// Which prompt one is: one of those the session asks whoever attends it, or the
/// terminal's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKey {
    Session(PromptId),
    /// The user renaming the session, which the terminal asks and answers itself.
    Rename,
}

enum Prompt {
    Approval {
        id: PromptId,
        request: Box<AuthorizationRequest>,
        input: PromptInput,
    },
    Questions {
        id: PromptId,
        agent: AgentId,
        background: bool,
        batch: Batch,
    },
    Rename(PromptInput),
}
pub struct UiPrompt {
    kind: Prompt,
    /// In view in place of the composer; dismissing it keeps it pending.
    shown: bool,
    /// The focus of an ordinary prompt suspended by a preempting one.
    resume: Option<Pane>,
}
impl UiPrompt {
    /// The session's prompt `id`, with nothing answered yet.
    fn session(id: PromptId, asked: Arc<Asked>, shown: bool) -> Self {
        let kind = match Arc::unwrap_or_clone(asked) {
            Asked::Approval(request) => Prompt::Approval {
                id,
                request: Box::new(request),
                input: PromptInput::default(),
            },
            Asked::Questions {
                questions,
                agent,
                background,
            } => Prompt::Questions {
                id,
                agent,
                background,
                batch: Batch {
                    drafts: questions.into_iter().map(QuestionDraft::new).collect(),
                    index: 0,
                    review: PromptInput::default(),
                    editing: false,
                },
            },
        };
        Self {
            kind,
            shown,
            resume: None,
        }
    }
    fn rename(current: String) -> Self {
        let mut input = PromptInput::default();
        input.editor.set(current);
        Self {
            kind: Prompt::Rename(input),
            shown: false,
            resume: None,
        }
    }
    pub fn key(&self) -> PromptKey {
        match self.kind {
            Prompt::Approval { id, .. } | Prompt::Questions { id, .. } => PromptKey::Session(id),
            Prompt::Rename(_) => PromptKey::Rename,
        }
    }
    /// The session's prompt, as opposed to the terminal's own rename prompt.
    pub(super) fn asked(&self) -> Option<PromptId> {
        match self.key() {
            PromptKey::Session(id) => Some(id),
            PromptKey::Rename => None,
        }
    }
    /// Escape hides these prompts without answering them.
    pub(crate) fn dismisses(&self) -> bool {
        matches!(
            self.kind,
            Prompt::Approval { .. }
                | Prompt::Questions {
                    background: false,
                    ..
                }
        )
    }
    fn input(&self) -> &PromptInput {
        match &self.kind {
            Prompt::Approval { input, .. } | Prompt::Rename(input) => input,
            Prompt::Questions { batch, .. } => {
                batch.current().map_or(&batch.review, |draft| &draft.input)
            }
        }
    }
    fn input_mut(&mut self) -> &mut PromptInput {
        match &mut self.kind {
            Prompt::Approval { input, .. } | Prompt::Rename(input) => input,
            Prompt::Questions { batch, .. } => batch.input_mut(),
        }
    }
    fn batch(&self) -> Option<&Batch> {
        match &self.kind {
            Prompt::Questions { batch, .. } => Some(batch),
            _ => None,
        }
    }
    fn batch_mut(&mut self) -> Option<&mut Batch> {
        match &mut self.kind {
            Prompt::Questions { batch, .. } => Some(batch),
            _ => None,
        }
    }
    pub fn takes_text(&self) -> bool {
        match &self.kind {
            Prompt::Rename(_) => true,
            Prompt::Approval { .. } => false,
            Prompt::Questions { batch, .. } => batch.current().is_some(),
        }
    }
    /// Clear the typed text as one undoable edit.
    pub(super) fn clear_input(&mut self) {
        let editor = &mut self.input_mut().editor;
        editor.erase(0..editor.text().len());
    }
}

/// A question page as the panel lays it out.
pub enum QuestionPage<'a> {
    Question(&'a Question, &'a PromptInput, &'a [bool]),
    /// The summary of every question's answer so far, as Markdown.
    Review(String),
}
impl QuestionPage<'_> {
    /// The page's own Markdown, laid out after the prompt's header.
    pub fn prompt(&self) -> &str {
        match self {
            Self::Question(question, ..) => question.prompt.as_str(),
            Self::Review(summary) => summary,
        }
    }
    /// Labelled suggestions with their descriptions, then the written answer. A question
    /// taking several shows each suggestion's box; a recommended one says so.
    pub fn choices(&self) -> Vec<(String, String)> {
        let Self::Question(question, _, ticked) = self else {
            let review = REVIEW_ITEMS
                .iter()
                .map(|(_, label)| ((*label).to_owned(), String::new()));
            return review.collect();
        };
        (question.options.iter().zip(ticked.iter()).enumerate())
            .map(|(index, (option, ticked))| {
                let ticked = match (question.multiple, ticked) {
                    (false, _) => "",
                    (true, true) => "[x] ",
                    (true, false) => "[ ] ",
                };
                let recommended = if option.recommended {
                    " (recommended)"
                } else {
                    ""
                };
                let label = format!("{ticked}{}: {}{recommended}", index + 1, option.label);
                (label, option.description.to_string())
            })
            .chain([(WRITE_ANSWER.into(), String::new())])
            .collect()
    }
    /// Each suggestion's preview, and the focused one's index among them, when the
    /// question has any.
    pub fn previews(&self) -> Option<(Vec<Option<&str>>, usize)> {
        let Self::Question(question, input, _) = self else {
            return None;
        };
        let previews: Vec<_> = (question.options.iter())
            .map(|option| option.preview.as_ref().map(|preview| preview.as_str()))
            .collect();
        previews
            .iter()
            .any(Option::is_some)
            .then_some((previews, input.choice))
    }
    /// What the editor under the choices collects.
    pub fn input_label(&self) -> &'static str {
        match self {
            // With nothing ticked there is nothing to comment on: the words are the answer.
            Self::Question(question, input, ticked)
                if question.multiple
                    && input.choice < question.options.len()
                    && !ticked.contains(&true) =>
            {
                "Answer:"
            }
            Self::Question(question, input, _) if input.choice < question.options.len() => {
                "Comment (optional):"
            }
            Self::Question(question, ..) if question.multiple => "Another answer (optional):",
            Self::Question(..) => "Answer:",
            Self::Review(_) => "",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApprovalAction {
    Allow,
    Deny,
    Details,
    Grant,
}
fn approval_items(
    request: &skyhook_display::tool::policy::AuthorizationRequest,
) -> Vec<(ApprovalAction, &'static str)> {
    let mut items = vec![
        (ApprovalAction::Allow, "Allow once"),
        (ApprovalAction::Deny, "Deny"),
        (ApprovalAction::Details, "Details"),
    ];
    if request.permissions.iter().any(|p| p.proposed.is_some()) {
        items.push((ApprovalAction::Grant, "Allow proposed scope until unload"));
    }
    items
}
/// The approval document's tool arguments in brief, then each of its other parts
/// whole on a line of its own: however long the arguments, every hop of a route
/// the call connects along shows.
fn approval_preview(document: &serde_json::Value) -> String {
    use crate::{text::brief, tui::format::pretty};
    let Some(parts) = document.as_object() else {
        return String::new();
    };
    let arguments = parts
        .get("tool")
        .map(|arguments| brief(&pretty(arguments), 240));
    let context = parts
        .iter()
        .filter(|(part, _)| *part != "tool")
        .map(|(part, value)| format!("{part}: {}", brief(&pretty(value), usize::MAX)));
    let text: Vec<_> = arguments.into_iter().chain(context).collect();
    text.join("\n")
}
#[derive(Clone, Copy)]
enum ReviewAction {
    Submit,
    Review,
}
/// The last choice on a question page: answer in writing instead of a suggestion.
const WRITE_ANSWER: &str = "Write an answer…";
const REVIEW_ITEMS: [(ReviewAction, &str); 2] = [
    (ReviewAction::Submit, "Submit answers"),
    (ReviewAction::Review, "Review again"),
];

impl App {
    /// A key for the prompt shown.
    pub(super) fn prompt_key(&mut self, key: KeyEvent) {
        let options = self.prompt_options().len();
        let takes_text = self.prompt_takes_text();
        let multiple = self.multiple_pages();
        let editing_page = multiple && self.page_index() < self.question_count();
        let old_choice = self.prompt_input().choice;
        let mut answer_changed = false;
        let old_index = self.page_index();
        let tickable = self.tickable();
        match key.code {
            KeyCode::Char(' ') if tickable && !self.page_editing() => {
                let batch = self.batch_mut().expect("checkbox on a question");
                let ticked = &mut batch.drafts[old_index].ticked[old_choice];
                *ticked = !*ticked;
                answer_changed = true;
            }
            KeyCode::Esc => {
                self.cancel_prompt();
                return;
            }
            // As in the composer: clear typed text, and back out of an empty field.
            KeyCode::Char('c') if key.modifiers.contains(M::CONTROL) => {
                if takes_text && !self.prompt_input().editor.text().is_empty() {
                    self.prompts
                        .front_mut()
                        .expect("active prompt")
                        .clear_input();
                    answer_changed = true;
                } else {
                    self.cancel_prompt();
                    return;
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                let (view, len) = self.prompt_view(key.modifiers.contains(M::CONTROL));
                view.page(key.code == KeyCode::PageDown, len);
            }
            KeyCode::Left | KeyCode::Right if multiple && !self.page_editing() => {
                self.switch_page(if key.code == KeyCode::Left { -1 } else { 1 });
            }
            KeyCode::Tab | KeyCode::BackTab if editing_page || tickable => {
                self.set_page_editing(!self.page_editing());
            }
            KeyCode::Up | KeyCode::BackTab | KeyCode::Down | KeyCode::Tab => {
                self.set_page_editing(false);
                if options > 0 {
                    let back = matches!(key.code, KeyCode::Up | KeyCode::BackTab);
                    let input = self.prompt_input_mut();
                    let step = if back { options - 1 } else { 1 };
                    input.choice = (input.choice + step) % options;
                    input.options_scrolled = false;
                }
            }
            KeyCode::Enter => self.answer(),
            // A choice-only prompt has no text to edit.
            _ if !takes_text => {}
            _ => {
                let edit = self.prompt_input_mut().editor.handle(key);
                if edit != EditOutcome::Ignored {
                    self.set_page_editing(true);
                }
                answer_changed = edit.text_changed();
            }
        }
        if editing_page
            && key.code != KeyCode::Enter
            && self.page_index() == old_index
            && (self.prompt_input().choice != old_choice || answer_changed)
        {
            self.invalidate_page();
        }
    }
}

impl App {
    pub fn prompt_input(&self) -> &PromptInput {
        self.prompts.front().expect("active prompt").input()
    }
    pub fn prompt_input_mut(&mut self) -> &mut PromptInput {
        self.prompts.front_mut().expect("active prompt").input_mut()
    }
    fn batch(&self) -> Option<&Batch> {
        self.prompts.front()?.batch()
    }
    fn batch_mut(&mut self) -> Option<&mut Batch> {
        self.prompts.front_mut()?.batch_mut()
    }
    pub fn question_page(&self) -> Option<QuestionPage<'_>> {
        self.batch().map(Batch::page)
    }
    pub fn page_index(&self) -> usize {
        self.batch().map_or(0, |batch| batch.index)
    }
    pub fn question_count(&self) -> usize {
        self.batch().map_or(0, |batch| batch.drafts.len())
    }
    pub fn page_editing(&self) -> bool {
        self.batch().is_some_and(|batch| batch.editing)
    }
    pub(super) fn set_page_editing(&mut self, editing: bool) {
        if let Some(batch) = self.batch_mut() {
            batch.editing = editing;
        }
    }
    pub(super) fn reveal_prompt(&mut self) {
        if let Some(prompt) = self.prompts.front_mut() {
            prompt.input_mut().options_scrolled = false;
        }
    }
    pub fn prompt_shown(&self) -> bool {
        self.prompts.front().is_some_and(|prompt| prompt.shown)
    }
    pub fn prompt_takes_text(&self) -> bool {
        self.prompts.front().is_some_and(UiPrompt::takes_text)
    }
    /// The session asks `asked` as its prompt `id`: it waits behind those already
    /// asked, or is shown if there is none.
    pub(super) fn asked(&mut self, id: PromptId, asked: Arc<Asked>) {
        let key = PromptKey::Session(id);
        if self.prompts.iter().any(|prompt| prompt.key() == key) {
            return;
        }
        let shown = self.prompts.is_empty();
        self.prompts.push_back(UiPrompt::session(id, asked, shown));
        if shown {
            self.leader = None;
        }
        self.dirty = true;
    }
    /// Ask the user for the session's title, starting from `current`: shown at once,
    /// ahead of what the session asks, which keeps its own state, every page of it.
    pub(super) fn ask_rename(&mut self, current: String) {
        if let Some(previous) = self.prompts.front_mut() {
            previous.resume = Some(self.focus);
        }
        self.prompts.push_front(UiPrompt::rename(current));
        self.activate_prompt();
        self.dirty = true;
    }
    /// Show what the session asks as the live slice just observed holds it: the
    /// prompts it no longer asks go, and those not shown yet join the rest.
    pub(super) fn sync_prompts(&mut self) {
        let held = self.snapshot.views.prompts.clone();
        let closed = |prompt: &UiPrompt| matches!(prompt.key(), PromptKey::Session(id) if !held.contains_key(&id));
        self.remove_prompts(closed);
        for (id, asked) in held {
            self.asked(id, asked);
        }
    }
    /// A new front prompt restores the focus it was suspended with, or else
    /// stays in view if the old one was.
    pub(super) fn remove_prompts(&mut self, remove: impl Fn(&UiPrompt) -> bool) {
        let Some(front) = self.prompts.front() else {
            return;
        };
        let (key, shown) = (front.key(), front.shown);
        self.prompts.retain(|prompt| !remove(prompt));
        if let Some(next) = self.prompts.front_mut() {
            if next.key() == key {
                return;
            }
            match next.resume.take() {
                Some(focus) => self.focus = focus,
                None => next.shown = shown,
            }
        }
        self.dirty = true;
    }
    /// Give the session's prompt `prompt` its answer. The session takes the first
    /// answer to reach it from any of its viewers: one it refuses, as another reached
    /// it first, is said here only.
    fn send_answer(&self, prompt: PromptId, answer: PromptAnswer) {
        self.call(Answer { prompt, answer }, |answered| {
            Some(Work::Toast(answered.err()?.to_string()))
        });
    }
    pub(super) fn cancel_prompt(&mut self) {
        let Some(front) = self.prompts.front() else {
            return;
        };
        let key = front.key();
        if front.dismisses() {
            // Dismissal is not cancellation: request and owned draft persist.
            self.prompts[0].shown = false;
            return;
        }
        self.remove_prompts(|prompt| prompt.key() == key);
        if let PromptKey::Session(id) = key {
            self.send_answer(id, PromptAnswer::Dismiss(Dismissed::Questions));
        }
    }
    pub(super) fn activate_prompt(&mut self) {
        let Some(prompt) = self.prompts.front_mut() else {
            return;
        };
        prompt.shown = true;
        self.focus = Pane::Composer;
        self.leader = None;
        self.menu = None;
    }
    /// The view of the prompt's choices or else its text, to scroll by hand,
    /// and how many rows that part lays out.
    pub(super) fn prompt_view(&mut self, options: bool) -> (&mut Viewport, usize) {
        let len = if options {
            self.render.prompt_option_rows
        } else {
            self.render.prompt_body_rows
        };
        let input = self.prompt_input_mut();
        input.options_scrolled |= options;
        let view = if options {
            &mut input.options
        } else {
            &mut input.body
        };
        (view, len)
    }
    pub fn prompt_options(&self) -> Vec<&str> {
        let Some(prompt) = self.prompts.front() else {
            return vec![];
        };
        fn labels<T>(items: Vec<(T, &str)>) -> Vec<&str> {
            items.into_iter().map(|(_, label)| label).collect()
        }
        match &prompt.kind {
            Prompt::Approval { request, .. } => labels(approval_items(request)),
            Prompt::Questions { batch, .. } => match batch.current() {
                Some(draft) => draft
                    .question
                    .options
                    .iter()
                    .map(|option| option.label.as_str())
                    .chain([WRITE_ANSWER])
                    .collect(),
                None => labels(REVIEW_ITEMS.to_vec()),
            },
            Prompt::Rename(_) => vec![],
        }
    }
    /// The prompt's plain text; a question page's own prompt is Markdown the panel
    /// lays out after it.
    pub fn prompt_text(&self) -> String {
        let Some(prompt) = self.prompts.front() else {
            return String::new();
        };
        match &prompt.kind {
            Prompt::Approval { request: r, .. } => {
                let declared = &self.catalog().profile.capabilities;
                let header = format!("Permission · agent {} · {}", r.agent.label(), r.tool);
                let asks = r
                    .permissions
                    .iter()
                    .map(|permission| permission.sentence(declared));
                let lines: Vec<_> = (std::iter::once(header).chain(asks))
                    .chain([approval_preview(&r.arguments)])
                    .collect();
                lines.join("\n")
            }
            Prompt::Questions { agent, .. } => format!("Agent {}", agent.label()),
            Prompt::Rename(_) => "Rename session\nLeave empty to use the automatic title".into(),
        }
    }
    /// The other questions, whose heights keep the panel stable when switching tabs.
    pub fn other_questions(&self) -> impl Iterator<Item = QuestionPage<'_>> {
        self.batch().into_iter().flat_map(|batch| {
            batch
                .drafts
                .iter()
                .enumerate()
                .filter(move |(i, _)| *i != batch.index)
                .map(|(_, draft)| draft.page())
        })
    }
    /// Each question's tab, then review when there are several.
    pub fn question_tabs(&self) -> Vec<(String, TabState)> {
        let Some(batch) = self.batch() else {
            return Vec::new();
        };
        let state = |index, answered| match (batch.index == index, answered) {
            (true, _) => TabState::Current,
            (false, true) => TabState::Answered,
            (false, false) => TabState::Open,
        };
        let mut tabs: Vec<_> = batch
            .drafts
            .iter()
            .enumerate()
            .map(|(index, draft)| {
                (
                    draft.question.header.to_string(),
                    state(index, draft.answer.is_some()),
                )
            })
            .collect();
        if batch.drafts.len() > 1 {
            tabs.push(("Review".to_owned(), state(batch.drafts.len(), false)));
        }
        tabs
    }
    /// Whether the current row has a checkbox, even while editing its comment.
    pub fn tickable(&self) -> bool {
        self.batch()
            .and_then(Batch::current)
            .is_some_and(|draft| draft.question.multiple && draft.input.choice < draft.ticked.len())
    }
    /// Whether the front prompt asks questions on pages to switch between.
    pub fn multiple_pages(&self) -> bool {
        self.question_count() > 1
    }
    pub(crate) fn switch_page(&mut self, delta: isize) {
        let Some(batch) = self.batch_mut() else {
            return;
        };
        // Review follows the last question, open however many are answered.
        let count = batch.drafts.len();
        if count > 1 {
            batch.select(batch.index.saturating_add_signed(delta).min(count));
        }
    }
    /// An edited page must be confirmed again before submission.
    pub(super) fn invalidate_page(&mut self) {
        if let Some(batch) = self.batch_mut()
            && let Some(draft) = batch.drafts.get_mut(batch.index)
        {
            draft.answer = None;
        }
    }
    pub(super) fn answer(&mut self) {
        let Some(prompt) = self.prompts.front_mut() else {
            return;
        };
        let key = prompt.key();
        let (id, answer) = match &mut prompt.kind {
            Prompt::Approval { id, request, input } => {
                let Some(&(action, _)) = approval_items(request).get(input.choice) else {
                    return;
                };
                let reply = match action {
                    ApprovalAction::Allow => ApprovalReply::Allow,
                    ApprovalAction::Deny => ApprovalReply::Deny { reason: None },
                    ApprovalAction::Grant => ApprovalReply::Grant,
                    ApprovalAction::Details => {
                        let catalog = self.phase.catalog(&self.drafts);
                        let declared = &catalog.profile.capabilities;
                        let permissions = request
                            .permissions
                            .iter()
                            .map(|permission| format!("- {}", permission.detail(declared)));
                        let text = format!(
                            "Agent {}\nTool {}\nArguments\n{}\nPermissions\n{}",
                            request.agent,
                            request.tool,
                            crate::tui::format::pretty(&request.arguments),
                            permissions.collect::<Vec<_>>().join("\n")
                        );
                        return self.info("Permission details", text);
                    }
                };
                (*id, PromptAnswer::Approval(reply))
            }
            Prompt::Questions { id, batch, .. } => {
                let Some(reply) = batch.confirm() else { return };
                (*id, PromptAnswer::Questions(reply))
            }
            Prompt::Rename(_) => {
                self.rename(self.prompt_input().editor.text());
                return self.remove_prompts(|prompt| prompt.key() == key);
            }
        };
        self.remove_prompts(|prompt| prompt.key() == key);
        self.send_answer(id, answer);
    }
}

/// Where a question batch's tab stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabState {
    /// The page in view.
    Current,
    Answered,
    Open,
}

#[cfg(test)]
mod tests {
    use super::super::tests::observe_until;
    use super::super::tests::*;
    use super::*;
    use crate::tui::app::input::InputTarget;
    use KeyCode::{Char, Down, Enter, Esc, Left, Right, Tab, Up};
    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyModifiers as M;
    use skyhook_display::session::{AgentDisplayState, SessionEvent, TitleSource, WaitReason};

    /// A root agent's request to run `true` in the workspace.
    fn approval_request() -> skyhook_display::tool::policy::AuthorizationRequest {
        use skyhook_display::tool::policy::{Capability, PermissionUse, ResourceId};
        let session = skyhook_display::identity::SessionId::from_bytes([1; 16]);
        let item = ResourceId::workspace(&"root".parse().unwrap(), &"item".into());
        skyhook_display::tool::policy::AuthorizationRequest {
            agent: skyhook_display::identity::AgentId::root(session),
            job: skyhook_base::job::JobId::new(1).unwrap(),
            parent: None,
            tool: "exec".into(),
            permissions: vec![PermissionUse::exact(Capability::Exec, item)],
            arguments: json!({"tool": {"command": ["true"]}}),
        }
    }

    fn confirmed_answers(app: &App) -> QuestionReply {
        app.batch()
            .into_iter()
            .flat_map(|batch| &batch.drafts)
            .filter_map(|draft| Some((draft.question.header.clone(), draft.answer.clone()?)))
            .collect()
    }
    fn has_suspended_prompt(app: &App) -> bool {
        app.prompts.iter().any(|prompt| prompt.resume.is_some())
    }
    fn suggestions() -> Vec<QuestionOption> {
        ["First", "Second"]
            .map(|label| option(label, &format!("Use {label}")))
            .into()
    }
    fn paste(app: &mut App, text: &str) {
        app.event(Event::Paste(text.into()));
    }

    #[tokio::test]
    async fn questions_open_and_accept_answers_while_inspecting_agents() {
        let (_root, mut app, asks) = asking_fixture().await;
        let child = app.root_agent().child(1);
        app.select(child.clone());
        app.editor.set("preserved draft".into());

        for focus in [Pane::Tree, Pane::Content] {
            app.focus = focus;
            let option = option("Continue", "Keep working");
            let answer = question(&mut app, &asks, "Choose a direction".into(), vec![option]).await;
            assert!(app.prompt_shown());
            let screen = draw(&mut app);
            assert!(app.render.tree_rect.height > 0);
            assert!(screen.contains("Choose a direction") && screen.contains("Continue"));
            key(&mut app, Enter, M::NONE);
            let reply = answer.await.unwrap().unwrap();
            assert_eq!(reply, texts(&[("answer", "Continue")]));
            assert_eq!(app.selected, child);
            assert!(app.focus == focus);
            assert_eq!(app.editor.text(), "preserved draft");
        }
    }

    /// Space ticks a suggestion while choosing and inserts a space while writing.
    /// The last choice makes the text another answer rather than a comment.
    #[tokio::test]
    async fn space_ticks_several() {
        let (_root, mut app, asks) = asking_fixture().await;
        let recommended = |label, recommended| QuestionOption {
            recommended,
            ..option(label, "Why")
        };
        let options = || {
            vec![
                recommended("a", false),
                recommended("b", true),
                recommended("c", true),
            ]
        };
        let several = || Question {
            multiple: true,
            ..titled("several", "Pick several", options())
        };
        let selected = |answers: &[&str]| answers.iter().map(|answer| answer.to_string()).collect();
        let reply = |answer| QuestionReply::from([("several".parse().unwrap(), answer)]);
        // Nothing starts ticked; Space ticks `a` and `b`; written text is another answer.
        let answer = asking(&mut app, &asks, false, vec![several()]).await;
        let screen = draw(&mut app);
        assert!(screen.contains("[ ] 2: b (recommended)"), "{screen}");
        assert!(screen.contains("Space tick"), "{screen}");
        // Nothing ticked or written answers nothing.
        key(&mut app, Enter, M::NONE);
        assert!(app.prompt_shown());
        key(&mut app, Char(' '), M::NONE);
        paste(&mut app, "d");
        press(&mut app, &[Char(' '), Char('e')]);
        press(&mut app, &[Down, Char(' '), Down, Down, Enter]);
        let expected = QuestionAnswer::Selected(selected(&["a", "b", "d e"]));
        assert_eq!(answer.await.unwrap().unwrap(), reply(expected));
        // Comment on a and b, replace b with c, then continue the comment.
        let answer = asking(&mut app, &asks, false, vec![several()]).await;
        press(&mut app, &[Char(' '), Down, Char(' ')]);
        press(&mut app, &[Char('n'), Char(' '), Char('b')]);
        let screen = draw(&mut app);
        assert!(screen.contains("Tab options"), "{screen}");
        key(&mut app, Tab, M::NONE);
        let screen = draw(&mut app);
        assert!(screen.contains("Space tick"), "{screen}");
        press(&mut app, &[Char(' '), Down, Char(' ')]);
        press(&mut app, &[Tab, Char(' '), Char('c'), Enter]);
        let expected = QuestionAnswer::SelectedCommented {
            answers: selected(&["a", "c"]),
            comment: "n b c".into(),
        };
        assert_eq!(answer.await.unwrap().unwrap(), reply(expected));
    }

    /// A batch's header names each question as a tab: the one in view, those answered,
    /// those still open, then review.
    #[tokio::test]
    async fn a_batch_shows_its_questions_as_tabs() {
        let (_root, mut app, asks) = asking_fixture().await;
        let batch = vec![
            ("auth", "How?", suggestions()),
            ("deploy", "Where?", suggestions()),
        ];
        let _answer = questions(&mut app, &asks, false, batch).await;
        let tabs = |states: [TabState; 3]| {
            let headers = ["auth", "deploy", "Review"].map(str::to_owned);
            headers.into_iter().zip(states).collect::<Vec<_>>()
        };
        use TabState::{Answered, Current, Open};
        assert_eq!(app.question_tabs(), tabs([Current, Open, Open]));
        key(&mut app, Enter, M::NONE);
        assert_eq!(app.question_tabs(), tabs([Answered, Current, Open]));
    }

    #[tokio::test]
    async fn question_navigation_preserves_unanswered_drafts_and_clamps() {
        let (_root, mut app, asks) = asking_fixture().await;
        let batch = vec![
            ("answer", "Choose", suggestions()),
            ("middle", "middle", vec![]),
            ("last", "last", vec![]),
        ];
        let _response = questions(&mut app, &asks, false, batch).await;

        key(&mut app, Left, M::NONE);
        assert_eq!(app.page_index(), 0);
        key(&mut app, Up, M::NONE);
        assert_eq!(app.prompt_input_mut().choice, 2);
        key(&mut app, Down, M::NONE);
        assert_eq!(app.prompt_input_mut().choice, 0);
        key(&mut app, Down, M::NONE);
        paste(&mut app, "comment");
        key(&mut app, Left, M::NONE);
        assert_eq!(app.page_index(), 0);
        assert_eq!(app.prompt_input_mut().editor.cursor(), 6);
        assert!(draw(&mut app).contains("comment"));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 24)).unwrap();
        terminal
            .draw(|frame| crate::tui::render::draw(frame, &mut app))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(cursor.x, cursor.y)].symbol(), "t");
        key(&mut app, Tab, M::NONE);
        app.prompt_input_mut().body.top = 5;
        app.prompt_input_mut().options.top = 5;
        key(&mut app, Right, M::NONE);
        let input = app.prompt_input_mut();
        assert_eq!((input.body.top, input.options.top), (0, 0));
        paste(&mut app, "draft");
        // Review follows the last question, open with answers missing, and clamps.
        press(&mut app, &[Tab, Right, Right, Right]);
        assert_eq!(app.page_index(), 3);
        let review = app.question_page().unwrap().prompt().to_owned();
        assert!(review.contains("**middle**: *unanswered*"), "{review}");
        key(&mut app, Left, M::NONE);
        assert_eq!(app.page_index(), 2);
        assert!(app.prompt_input_mut().editor.text().is_empty());
        assert!(confirmed_answers(&app).is_empty());
        key(&mut app, Esc, M::NONE);
        assert!(!app.prompt_shown());
        assert_eq!(app.prompts.len(), 1);
        chord(&mut app, KeyCode::Char('r'));
        assert!(app.prompt_shown());
        assert_eq!(app.page_index(), 2);
        key(&mut app, Left, M::NONE);
        assert_eq!(app.prompt_input_mut().editor.text(), "draft");
        key(&mut app, Left, M::NONE);
        let input = app.prompt_input_mut();
        assert_eq!((input.choice, input.editor.text()), (1, "comment"));
        assert_eq!(input.editor.cursor(), 6);
        assert!(confirmed_answers(&app).is_empty());
    }

    #[tokio::test]
    async fn question_navigation_enter_wraps_skips_before_review_and_submit() {
        let (_root, mut app, asks) = asking_fixture().await;
        let batch = vec![("answer", "First", vec![]), ("last", "Last", vec![])];
        let response = questions(&mut app, &asks, false, batch).await;

        app.switch_page(2); // Review is a bounded page, not an invalid question index.
        app.prompt_input_mut().choice = 2;
        app.answer();
        assert_eq!(app.page_index(), 2);
        app.prompt_input_mut().choice = 0;
        app.answer(); // Submit returns to the first missing answer instead.
        assert_eq!(app.page_index(), 0);
        assert!(confirmed_answers(&app).is_empty());
        assert_eq!(app.prompts.len(), 1);
        app.prompt_input_mut().editor.set(String::new());

        key(&mut app, Right, M::NONE);
        paste(&mut app, "second");
        key(&mut app, Enter, M::NONE);
        assert_eq!(app.page_index(), 0);
        assert_eq!(confirmed_answers(&app).len(), 1);
        key(&mut app, Enter, M::NONE); // Empty free-batch stays unanswered.
        assert_eq!(app.page_index(), 0);
        assert_eq!(app.prompts.len(), 1);
        paste(&mut app, "first");
        key(&mut app, Enter, M::NONE);
        assert_eq!(app.prompt_input_mut().editor.text(), "second");
        key(&mut app, Enter, M::NONE);
        assert_eq!(app.page_index(), 2); // Review, not submission.
        key(&mut app, Right, M::NONE);
        assert_eq!(app.page_index(), 2);
        key(&mut app, Left, M::NONE); // Review can return to last question.
        assert_eq!(app.page_index(), 1);
        paste(&mut app, " revised");
        assert!(!confirmed_answers(&app).contains_key("last"));
        press(&mut app, &[Tab, Left, Enter]);
        assert_eq!(app.prompt_input_mut().editor.text(), "second revised");
        press(&mut app, &[Enter, Enter]);
        let reply = response.await.unwrap().unwrap();
        assert_eq!(
            reply,
            texts(&[("answer", "first"), ("last", "second revised")])
        );
    }

    #[tokio::test]
    async fn single_question_editing_is_plain_text() {
        let (_root, mut app, asks) = asking_fixture().await;
        let response = question(&mut app, &asks, "Single".into(), vec![]).await;
        paste(&mut app, "abc");
        key(&mut app, Left, M::NONE);
        assert_eq!(app.prompt_input_mut().editor.cursor(), 2);
        key(&mut app, Enter, M::NONE);
        assert_eq!(
            response.await.unwrap().unwrap(),
            texts(&[("answer", "abc")])
        );
        assert!(app.prompts.is_empty());
    }

    /// The session takes the first answer to reach it. One this terminal sends after
    /// another viewer's is refused, which it says in a toast: whoever asked is told
    /// the other viewer's answer.
    #[tokio::test]
    async fn an_answer_another_viewer_beat_is_said_in_a_toast() {
        let (_root, mut app, asks) = asking_fixture().await;
        let mut work = capture_work(&mut app);
        let response = question(&mut app, &asks, "Question".into(), suggestions()).await;
        let prompt = *app.snapshot.views.prompts.keys().next().unwrap();
        let answer = PromptAnswer::Dismiss(Dismissed::Questions);
        let theirs = app.viewer().unwrap().call(Answer { prompt, answer });
        bounded(theirs).await.unwrap();
        key(&mut app, Enter, M::NONE);
        assert!(app.prompts.is_empty());
        while app.toast.is_none() {
            let refused = recv(&mut work).await;
            app.work(refused);
        }
        assert!(response.await.unwrap().is_err());
    }

    /// Ctrl+c clears a prompt's text as it clears the composer's, then backs out of
    /// the empty prompt; the composer's draft is never touched.
    #[tokio::test]
    async fn ctrl_c_clears_prompt_text_then_cancels() {
        let (_root, mut app) = fixture().await;
        paste(&mut app, "composer draft");
        app.rename_session();
        paste(&mut app, "title");
        key(&mut app, Char('c'), M::CONTROL);
        assert!(app.prompt_input().editor.text().is_empty());
        assert_eq!(app.prompts.len(), 1);
        key(&mut app, Char('c'), M::CONTROL);
        assert!(app.prompts.is_empty());
        assert_eq!(app.editor.text(), "composer draft");
    }

    /// A rename edits the title in its own input. It starts from the user's title,
    /// or empty from an automatic one. Esc keeps the title; Enter saves a user
    /// title, or clears it when empty.
    #[tokio::test]
    async fn rename_prompt_edits_the_title() {
        use skyhook_display::session::SessionTitle;
        let (_root, mut app) = fixture().await;
        let title = |text: &str, source| {
            let text = text.into();
            Some(SessionTitle { text, source })
        };
        app.title = title("first prompt", TitleSource::Prompt);
        app.rename_session();
        assert!(app.prompt_shown());
        assert!(app.prompt_input().editor.text().is_empty());
        assert!(draw(&mut app).contains("Rename session"));
        paste(&mut app, "discarded");
        key(&mut app, Esc, M::NONE);
        assert!(app.prompts.is_empty());
        app.rename_session();
        app.prompt_input_mut().editor.set(" My \n title ".into());
        key(&mut app, Enter, M::NONE);
        // Were the cancelled rename saved, its title would be observed first.
        let renamed = SessionEvent::TitleSet {
            title: "My title".into(),
            source: TitleSource::User,
        };
        assert_eq!(next_title_change(&mut app).await, renamed);
        app.title = title("My title", TitleSource::User);
        app.rename_session();
        assert_eq!(app.prompt_input().editor.text(), "My title");
        key(&mut app, Char('c'), M::CONTROL);
        key(&mut app, Enter, M::NONE);
        assert_eq!(
            next_title_change(&mut app).await,
            SessionEvent::TitleCleared
        );
        assert!(app.prompts.is_empty());
    }

    #[tokio::test]
    async fn question_comments_survive_batch_review() {
        let (_root, mut app, asks) = asking_fixture().await;
        let batch = vec![
            ("answer", "Choose", suggestions()),
            ("next", "Anything else?", vec![]),
        ];
        let response = questions(&mut app, &asks, false, batch).await;

        key(&mut app, Down, M::NONE);
        paste(&mut app, "my comment");
        key(&mut app, Enter, M::NONE);
        assert!(app.prompt_input_mut().editor.text().is_empty());
        paste(&mut app, "freeform");
        key(&mut app, Enter, M::NONE);
        let review = app.question_page().unwrap().prompt().to_owned();
        assert!(review.contains("my comment"), "{review}");
        press(&mut app, &[Down, Enter]); // Review again.
        assert_eq!(app.page_index(), 0);
        let input = app.prompt_input_mut();
        assert_eq!((input.choice, input.editor.text()), (1, "my comment"));
        paste(&mut app, " amended");
        key(&mut app, Enter, M::NONE);
        assert_eq!(app.prompt_input_mut().editor.text(), "freeform");
        press(&mut app, &[Enter, Enter]);
        let mut expected = texts(&[("next", "freeform")]);
        let commented = QuestionAnswer::Commented {
            answer: "Second".into(),
            comment: "my comment amended".into(),
        };
        expected.insert("answer".parse().unwrap(), commented);
        assert_eq!(response.await.unwrap().unwrap(), expected);
        // A blank comment is dropped, free-batch text is untrimmed and
        // whitespace-only free-batch input never confirms.
        let response = question(&mut app, &asks, "Choose".into(), suggestions()).await;
        app.prompt_input_mut().choice = 2;
        app.prompt_input_mut().editor.set(" free batch ".into());
        app.answer();
        let reply = response.await.unwrap().unwrap();
        assert_eq!(reply, texts(&[("answer", " free batch ")]));
        let _response = question(&mut app, &asks, "Write".into(), vec![]).await;
        app.prompt_input_mut().editor.set(" ".into());
        app.answer();
        assert!(confirmed_answers(&app).is_empty());
        assert_eq!(app.prompts.len(), 1);
    }

    #[tokio::test]
    async fn rename_preempts_overlays_and_restores_partial_question_batches() {
        let (_root, mut app, asks) = asking_fixture().await;
        for saved in [true, false] {
            app.editor.set("composer draft".into());
            app.focus = Pane::Tree;
            let batch = vec![
                ("answer", "First question", vec![]),
                ("second", "Second question", vec![]),
            ];
            let answer = questions(&mut app, &asks, false, batch).await;
            paste(&mut app, "first answer");
            key(&mut app, Enter, M::NONE);
            paste(&mut app, "unfinished answer");
            let input = app.prompt_input_mut();
            (input.body.top, input.options.top, input.options_scrolled) = (3, 2, true);
            app.info("Details", "An open menu".into());
            app.rename_session();
            assert!(matches!(app.input_target(), InputTarget::Prompt));
            assert!(app.menu.is_none());
            assert_eq!(app.prompts.front().unwrap().key(), PromptKey::Rename);
            assert!(app.prompt_input_mut().editor.text().is_empty());
            assert!(confirmed_answers(&app).is_empty());
            paste(&mut app, "new title");
            assert!(draw(&mut app).contains("Rename session"));
            if saved {
                key(&mut app, Enter, M::NONE);
                let renamed = SessionEvent::TitleSet {
                    title: "new title".into(),
                    source: TitleSource::User,
                };
                assert_eq!(next_title_change(&mut app).await, renamed);
            } else {
                key(&mut app, Esc, M::NONE);
            }
            assert!(app.prompt_shown() && app.focus == Pane::Tree);
            assert_eq!(app.page_index(), 1);
            let input = app.prompt_input_mut();
            assert_eq!(input.editor.text(), "unfinished answer");
            assert_eq!(
                (input.body.top, input.options.top, input.options_scrolled),
                (3, 2, true)
            );
            assert_eq!(
                confirmed_answers(&app),
                texts(&[("answer", "first answer")])
            );
            assert_eq!(app.editor.text(), "composer draft");
            assert!(!has_suspended_prompt(&app));
            press(&mut app, &[Enter, Enter]);
            let reply = answer.await.unwrap().unwrap();
            let expected = [("answer", "first answer"), ("second", "unfinished answer")];
            assert_eq!(reply, texts(&expected));
        }
    }

    #[tokio::test]
    async fn rename_takes_priority_over_dismissed_requests() {
        let (_root, mut app, asks) = asking_fixture().await;
        let answer = question(&mut app, &asks, "Question".into(), vec![]).await;
        paste(&mut app, "saved answer");
        key(&mut app, Esc, M::NONE);
        app.rename_session();
        assert!(app.prompt_shown());
        let keys: Vec<_> = app.prompts.iter().map(UiPrompt::key).collect();
        assert!(matches!(
            keys[..],
            [PromptKey::Rename, PromptKey::Session(_)]
        ));
        key(&mut app, Esc, M::NONE);
        assert!(!app.prompt_shown());
        assert_eq!(app.prompt_input_mut().editor.text(), "saved answer");
        chord(&mut app, KeyCode::Char('r'));
        key(&mut app, Enter, M::NONE);
        let reply = answer.await.unwrap().unwrap();
        assert_eq!(reply, texts(&[("answer", "saved answer")]));
    }

    #[tokio::test]
    async fn cancelled_suspended_questions_do_not_leak_into_later_prompts() {
        let (_root, mut app, mut model, asks) = played_fixture().await;
        let answer = question(&mut app, &asks, "Question".into(), vec![]).await;
        paste(&mut app, "abandoned answer");
        app.rename_session();
        // Whoever asked gives up: the session withdraws the question under the rename.
        answer.abort();
        observe_until(&mut app, |app| app.prompts.len() == 1).await;
        key(&mut app, Esc, M::NONE);
        assert!(!has_suspended_prompt(&app));
        assert!(app.prompts.is_empty());
        // Closing the only prompt redraws.
        let answer = question(&mut app, &asks, "Question".into(), vec![]).await;
        app.dirty = false;
        answer.abort();
        observe_until(&mut app, |app| app.prompts.is_empty()).await;
        assert!(app.dirty);
        let batch = vec![
            ("answer", "Background question", vec![]),
            ("second", "Second question", vec![]),
        ];
        let cancelled = questions(&mut app, &asks, true, batch).await;
        paste(&mut app, "partial answer");
        key(&mut app, Enter, M::NONE);
        assert_eq!(confirmed_answers(&app).len(), 1);
        key(&mut app, Esc, M::NONE);
        assert!(cancelled.await.unwrap().is_err());
        assert!(app.prompts.is_empty());
        assert!(confirmed_answers(&app).is_empty());
        chord(&mut app, KeyCode::Char('r'));
        assert!(!app.prompt_shown());
        let earlier = question(&mut app, &asks, "Next question".into(), vec![]).await;
        assert!(app.prompt_input_mut().editor.text().is_empty());
        key(&mut app, Esc, M::NONE);
        app.queue_stopped = true;
        app.submit("A new direction".into());
        assert_eq!(app.queue.len(), 1);
        chord(&mut app, KeyCode::Char('r'));
        assert!(app.prompt_shown());
        let later = question(&mut app, &asks, "Later?".into(), vec![]).await;
        assert!(app.resume_stopped_queue());
        // Once the session takes the queued message, questions asked before
        // and after its submission are both still answerable.
        let turn = model.turn().await;
        for (question, text) in [(earlier, "first answer"), (later, "second answer")] {
            assert!(app.prompt_shown());
            paste(&mut app, text);
            key(&mut app, Enter, M::NONE);
            let reply = bounded(async { question.await }).await.unwrap().unwrap();
            assert_eq!(reply, texts(&[("answer", text)]));
        }
        turn.answer("done");
        chord(&mut app, KeyCode::Char('r'));
        assert!(!app.prompt_shown());
    }

    /// However long the tool's arguments, they are shown in brief and every hop of
    /// the route after them whole.
    #[test]
    fn approval_preview_leads_with_the_tool_arguments() {
        let mut document = approval_request().arguments;
        document["tool"]["command"] = json!(["x".repeat(500)]);
        let arguments = crate::tui::format::pretty(&document["tool"]);
        let hop = |name: &str| json!({"name": name, "host": format!("{name}.example.com")});
        document["route"] = json!({"route": [hop("edge"), hop("build")]});
        let preview = approval_preview(&document);
        let (shown, route) = preview.split_once('\n').unwrap();
        assert_eq!(shown, crate::text::brief(&arguments, 240));
        assert_eq!(
            route,
            r#"route: { "route": [ { "name": "edge", "host": "edge.example.com" }, { "name": "build", "host": "build.example.com" } ] }"#
        );
    }

    /// A request that proposes a grant, as writing a file outside the workspace does, is
    /// offered it beside the checked actions; one that proposes none, as a command, is
    /// not.
    #[tokio::test]
    async fn approval_dispatch_uses_checked_actions_and_only_offers_proposed_grants() {
        let (_root, mut app, _model, session) = super::super::tests::attended_fixture().await;
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().join("written");
        let write = format!("return await tool.write({{path: {path:?}, content: ''}});");
        let mut request = approval_request();
        request.permissions[0].proposed = None;
        assert_eq!(approval_items(&request).len(), 3);

        let ran = tokio::spawn(async move { session.run_script(write).await });
        asked(&mut app).await;
        assert_eq!(app.prompt_options().len(), 4);
        let pending = app.agent_status(&app.projection.agents[0]);
        assert_eq!(pending, AgentDisplayState::Waiting(WaitReason::Permission));
        app.prompt_input_mut().choice = 2;
        app.answer();
        assert!(app.menu.is_some());
        assert_eq!(app.prompts.len(), 1);
        app.menu = None;
        app.prompt_input_mut().choice = 3;
        app.answer();
        // The prompt stops counting before the session acknowledges the answer.
        assert_ne!(app.agent_status(&app.projection.agents[0]), pending);
        bounded(ran).await.unwrap().unwrap();
        assert!(path.exists());
        assert!(app.prompts.is_empty());
    }
}
