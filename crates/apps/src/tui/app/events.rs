use super::extensions::Shown;
use super::input::InputTarget;
use super::{App, PASTE_COLLAPSE_LINES, Pane, SCROLL_STEP, Stage, TOAST_TTL, menus, observation};
use crate::tui::commands::Command;
use crate::tui::editor::TextField;
use crate::tui::format;
use crate::tui::model;
use crate::tui::model::{LoadedOutput, OutputAttempt, Tab, Ticket};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers as M, MouseButton, MouseEventKind,
};
use skyhook::attachment::AttachmentError;
use skyhook_base::job::JobId;
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::SessionTitle;
use skyhook_display::{AgentGrants, Loaded, Output, OutputPush, Refusal, Supplied};
use skyhook_media::Attachment;
use tokio_util::task::AbortOnDropHandle;

/// Whether a continuation owns the root's UI operation or leaves it untouched.
pub enum Operation {
    Owned,
    Joined,
}

pub enum Work {
    /// A page of view `view` as its product supplied it, followed for what `open` shows.
    ExtensionView {
        view: usize,
        open: skyhook_display::product::page::Disclosed,
        supplied: Supplied,
    },
    /// The session took the oldest batch on its way.
    QueueSent(skyhook_display::Enqueued),
    /// The session took none of the oldest batch on its way.
    QueueRefused {
        refusal: Refusal,
    },
    QueueEdit {
        row: skyhook_display::agent::RowId,
        result: Result<skyhook_display::Queued, Refusal>,
    },
    EditFinished {
        row: skyhook_display::agent::RowId,
        failed: Option<(Refusal, Option<skyhook_display::Queued>)>,
    },
    /// The session took on the script this app offered it.
    Scripted(skyhook_display::Scripted),
    /// How the session says this app's script `job` ended.
    ScriptEnded {
        job: JobId,
        ended: skyhook_display::job::Ended,
    },
    /// The root's operation this app owned ended, or was never taken on.
    Done {
        result: Result<(), crate::OperationError>,
    },
    /// A continuation was taken, or refused; what it restarted runs from the revision
    /// it carries, if any.
    Continued {
        operation: Operation,
        result: Result<Option<u64>, crate::OperationError>,
    },
    /// A job's output as its subscription first read it.
    Output {
        attempt: OutputAttempt,
        result: Box<LoadedOutput>,
    },
    /// A job's output as its subscription read it since.
    Followed {
        job: JobId,
        result: Box<LoadedOutput>,
    },
    MenuLoaded(menus::MenuLoaded),
    File {
        draft: Ticket,
        result: Result<Attachment, AttachmentError>,
    },
    /// A draft opened its session, or the opening itself was refused.
    Started {
        result: Result<Box<skyhook::display::Viewer>, Refusal>,
    },
    /// The drafts' catalog, asked again.
    Drafted(Box<Result<skyhook_display::DraftCatalog, Refusal>>),
    /// What `attempt` read on first observing a session or after losing updates.
    Observed {
        attempt: Ticket,
        result: observation::Reobserved,
    },
    /// A page of the viewed history, read for the window `window` on `direction`.
    Page {
        window: u64,
        direction: model::Direction,
        result: Result<Box<Loaded>, Refusal>,
    },
    /// Interface feedback from a task the app spawned.
    Toast(String),
    /// A notice for the session's root from a task the app spawned.
    Notice(String),
    /// A notice for `agent` that `session` did not journal, or could not as it no
    /// longer runs.
    Unsaved {
        session: SessionId,
        agent: AgentId,
        message: String,
    },
    Interrupted {
        count: usize,
    },
    /// The session activated on the model chosen for its gone root's.
    Activated(Result<(), Refusal>),
    /// What the session holds of the agent the sidebar asked about.
    Grants {
        key: super::session::GrantsKey,
        grants: AgentGrants,
    },
    Title {
        ticket: Ticket,
        title: Result<Option<SessionTitle>, Refusal>,
    },
    Stopped,
    HighlightsReady,
}
/// What the held left button is doing in the transcript.
#[derive(Default)]
pub(super) enum Gesture {
    #[default]
    Released,
    /// Held without moving. Releasing toggles `toggle`'s entry when pressed
    /// on its toggle, and never moves or copies the selection, whose text
    /// may have reflowed under the pointer.
    Pressed { toggle: Option<model::EntryKey> },
    /// Moved while held: the selection follows each motion of the pointer,
    /// and is copied when released.
    Dragging,
    /// Held on the scrollbar: the view follows the pointer down the track.
    Thumb,
    /// Pressed on a page's toggle, which a release on the same toggle applies.
    PressedPage(skyhook_display::product::page::Toggle),
}

#[derive(Clone)]
pub enum Hit {
    Agent(AgentId),
    /// A conversation entry, and whether clicking it opens or closes it.
    Entry {
        index: usize,
        toggles: bool,
    },
    Menu(usize),
    Tab(Tab),
    ExtensionTab(usize),
    Composer,
    Attachments,
    Attention,
    Sessions,
    SessionTitle,
    Queue,
    PromptChoice(usize),
    /// A row of the draft's scope panel.
    ScopeField(usize),
    Latest,
    /// The transcript's scrollbar track.
    Scrollbar,
    /// What a row of an extension's page opens or closes.
    Page(skyhook_display::product::page::Toggle),
}
impl App {
    pub fn work(&mut self, work: Work) {
        match work {
            Work::ExtensionView {
                view,
                open,
                supplied,
            } => self.extension_loaded(view, open, supplied),
            Work::Started { result: Ok(viewer) } => self.session_started(*viewer),
            Work::Started { result: Err(error) } => self.start_failed(error),
            Work::Drafted(result) => self.drafted(*result),
            Work::Observed { attempt, result } => self.observed_again(&attempt, result),
            Work::Page {
                window,
                direction,
                result,
            } => self.page_loaded(window, direction, result),
            Work::QueueSent(enqueued) => self.queue_sent(enqueued),
            Work::QueueRefused { refusal } => self.queue_refused(&refusal),
            Work::QueueEdit { row, result } => self.queue_edit(row, result),
            Work::EditFinished { row, failed } => self.edit_finished(row, failed),
            Work::Interrupted { count } => {
                if count > 0 {
                    // Journal the status only for an interruption that happened.
                    self.root_notice("Interrupted");
                } else {
                    // UI-only: nothing was stopped, so nothing is recorded.
                    self.toast("Nothing to interrupt");
                }
            }
            Work::Activated(Ok(())) => {
                self.resume_stopped_queue();
            }
            Work::Grants { key, grants } => self.grants_read(key, grants),
            Work::Activated(Err(error)) => {
                let error = crate::tui::format::refusal(&error);
                self.notice(format!("Could not switch the session's model: {error}"));
            }
            Work::Scripted(scripted) => self.script_started(scripted),
            Work::ScriptEnded { job, ended } => self.script_ended(job, ended),
            Work::Done { result } => self.root_operation_ended(result),
            Work::Continued {
                operation,
                result: Ok(revision),
            } => {
                // Busy until the snapshot shows what was taken running.
                if let Some(revision) = revision {
                    self.activity_revision = self.activity_revision.max(revision);
                }
                if let Operation::Owned = operation {
                    self.claim_root(super::lifecycle::Claim::Free);
                }
            }
            Work::Continued {
                operation: Operation::Owned,
                result: Err(error),
            } => self.root_operation_ended(Err(error)),
            Work::Continued {
                operation: Operation::Joined,
                result: Err(error),
            } => self.report(&error),
            Work::Output { attempt, result } => {
                if let Some(job) = self.outputs.complete(attempt, *result) {
                    self.content_cache.invalidate_job(job);
                    self.content_dirty = true;
                }
            }
            Work::Followed { job, result } => {
                if let Some(job) = self.outputs.followed(job, *result) {
                    self.content_cache.invalidate_job(job);
                    self.content_dirty = true;
                }
            }
            Work::MenuLoaded(loaded) => {
                if !self.menu_loaded(loaded) {
                    return;
                }
            }
            Work::File { draft, result } => {
                let Some((editor, pending)) = self.attachment_target(&draft) else {
                    return;
                };
                *pending -= 1;
                match result {
                    Ok(attachment) => {
                        let notice = attachment
                            .file()
                            .map(|file| format!("Attached {}", file.display()));
                        editor.attach(attachment);
                        if let Some(notice) = notice {
                            self.toast(notice);
                        }
                    }
                    Err(error) => self.toast(error.to_string()),
                }
            }
            Work::Toast(message) => self.toast(message),
            Work::Notice(message) => self.root_notice(message),
            Work::Unsaved {
                session,
                agent,
                message,
            } => {
                if self.session_id() == Some(session) {
                    self.push_local(agent, message);
                }
            }
            Work::Title { ticket, title } if ticket.matches(&self.title_ticket) => {
                match title {
                    Ok(title) => self.title = title,
                    Err(error) => {
                        self.local_notice(format!("Could not read session title: {error}"))
                    }
                }
                self.dirty = true;
            }
            Work::Title { .. } => {}
            Work::Stopped => self.stage = Stage::Stopped,
            Work::HighlightsReady => {
                self.render.highlights.poll();
            }
        }
        self.dirty = true;
    }
    pub(super) fn root_operation_ended(&mut self, result: Result<(), crate::OperationError>) {
        self.claim_root(super::lifecycle::Claim::Free);
        if let Err(error) = result {
            self.report(&error);
            self.queue_stopped = true;
        }
    }
    /// Report an operation's failure, except a failed journal: the session it
    /// stopped shows that.
    fn report(&mut self, error: &crate::OperationError) {
        let notice = match error {
            _ if error.journal_failed() => return,
            crate::OperationError::Refused(refusal) => crate::tui::format::refusal(refusal),
            error => error.to_string(),
        };
        self.root_notice(notice);
    }
    pub fn tick(&mut self) {
        self.tick_count = self.tick_count.wrapping_add(1);
        let clock = format::Clock::now();
        // Live counters are painted; only a new day changes entries, dating earlier times.
        if std::mem::replace(&mut self.clock, clock).day() != clock.day() {
            self.content_dirty = true;
            self.dirty = true;
        }
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > TOAST_TTL)
        {
            self.toast = None;
            self.dirty = true;
        }
        self.retry_observation();
        self.retry_extension();
        self.deliver_queue();
        self.dirty |= self.render.animating;
        // Retire completed child rows once, rather than redrawing forever while idle.
        self.dirty |= self.projection.retire_completed_grace();
    }
    /// Follow `job`'s output while its card is shown, as a slot for its first read
    /// allows.
    pub(super) fn fetch_output(&mut self, job: JobId) {
        let Some(viewer) = self.viewer().cloned() else {
            return;
        };
        let Some(attempt) = self.outputs.begin(job) else {
            return;
        };
        let tx = self.tx.clone();
        let following = tokio::spawn(async move {
            let (result, subscription) = match viewer.follow_output(Output::whole(job)).await {
                Ok((read, subscription)) => (Ok(read), Some(subscription)),
                Err(refusal) => (Err(refusal), None),
            };
            let result = Box::new(result);
            if tx.send(Work::Output { attempt, result }).is_err() {
                return;
            }
            let Some(mut subscription) = subscription else {
                return;
            };
            // A card follows the whole, which is held whole.
            while let Ok(OutputPush::Replaced(read) | OutputPush::Followed(read)) =
                subscription.recv().await
            {
                let result = Box::new(Ok(read));
                if tx.send(Work::Followed { job, result }).is_err() {
                    return;
                }
            }
        });
        self.outputs.follow(job, AbortOnDropHandle::new(following));
    }
    pub fn event(&mut self, event: Event) {
        if matches!(&event, Event::Key(key) if key.kind == KeyEventKind::Release) {
            return;
        }
        self.refresh_menu();
        if matches!(&event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved && self.hover == Some((mouse.column, mouse.row)))
        {
            return;
        }
        if let Event::Mouse(mouse) = &event
            && mouse.kind == MouseEventKind::Moved
        {
            if let Some(menu) = &mut self.menu {
                let point = (mouse.column, mouse.row);
                self.hover = Some(point);
                // Palettes own hover while open. Only real pointer movement
                // changes the keyboard selection; drawing never re-applies it.
                if let Some(index) = self
                    .render
                    .hits
                    .iter()
                    .rev()
                    .find_map(|(rect, hit)| match hit {
                        Hit::Menu(index) if rect.contains(point.into()) => Some(*index),
                        _ => None,
                    })
                    && menu.point(index)
                {
                    self.dirty = true;
                }
                return;
            }
            let target = |point: Option<(u16, u16)>| {
                point.and_then(|point| {
                    self.render.hits.iter().position(|(rect, hit)| {
                        rect.contains(point.into())
                            && match hit {
                                Hit::Agent(_) | Hit::Page(_) => true,
                                Hit::Entry { index, .. } => self
                                    .entries()
                                    .get(*index)
                                    .is_some_and(|entry| entry.expandable()),
                                _ => false,
                            }
                    })
                })
            };
            let point = (mouse.column, mouse.row);
            if target(self.hover) == target(Some(point)) {
                self.hover = Some(point);
                return;
            }
        }
        self.dirty = true;
        // A host view has no text to select: only the wheel and its toggles reach it.
        if let Event::Mouse(mouse) = &event
            && matches!(self.panel, Shown::Extension(_))
            && !matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::Moved
            )
            && !(matches!(
                mouse.kind,
                MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
            ) && self.render.hits.iter().any(|(rect, hit)| {
                matches!(hit, Hit::Page(_)) && rect.contains((mouse.column, mouse.row).into())
            }))
            && self
                .render
                .content_rect
                .contains((mouse.column, mouse.row).into())
            && self.menu.is_none()
            && !self.prompt_shown()
        {
            return;
        }
        match event {
            Event::Key(mut key) => {
                key.kind = KeyEventKind::Press;
                key.state = crossterm::event::KeyEventState::NONE;
                self.key(key);
            }
            Event::Paste(text) => {
                let text = format::clean(&text);
                match self.input_target() {
                    InputTarget::Menu => {
                        if let Some(menu) = &mut self.menu {
                            menu.filter(|input| input.insert(&text));
                        }
                    }
                    InputTarget::Prompt if self.prompt_takes_text() => {
                        let outcome = self.prompt_input_mut().editor.insert(&text);
                        if outcome.text_changed() {
                            self.set_page_editing(true);
                            self.invalidate_page();
                        }
                    }
                    InputTarget::Pane(Pane::Scope) => self.scope_paste(&text),
                    _ if self.composer_input() => {
                        if text.lines().count() > PASTE_COLLAPSE_LINES {
                            self.editor.insert_paste(text);
                        } else {
                            self.editor.insert(&text);
                        }
                        self.composer_scroll = None;
                    }
                    InputTarget::Prompt | InputTarget::Pane(_) => {}
                }
            }
            Event::Mouse(mouse) => {
                let point = (mouse.column, mouse.row);
                match mouse.kind {
                    MouseEventKind::Moved => self.hover = Some(point),
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let up = mouse.kind == MouseEventKind::ScrollUp;
                        let step = if up { -SCROLL_STEP } else { SCROLL_STEP };
                        if self.menu.is_some() {
                            let key = if up { KeyCode::Up } else { KeyCode::Down };
                            self.menu_key(KeyEvent::new(key, M::NONE));
                        } else if matches!(self.input_target(), InputTarget::Prompt)
                            && self.render.composer_rect.contains(point.into())
                        {
                            let options = self.render.prompt_options_rect.contains(point.into());
                            let (view, len) = self.prompt_view(options);
                            view.scroll(step, len);
                        } else if self.composer_input()
                            && self.render.composer_rect.contains(point.into())
                            && self.composer_overflows()
                        {
                            self.scroll_composer(step);
                        } else if self.render.tree_rect.contains(point.into()) {
                            let len = self.tree_agents().len();
                            self.tree_view.scroll(step, len);
                        } else {
                            self.scroll(step);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.gesture = Gesture::Pressed { toggle: None };
                        self.selection = None;
                        // An open palette owns the pointer, as it owns hover: the
                        // transcript beneath it is not selectable.
                        let mut select_text = self.menu.is_none();
                        if let Some((_, hit)) = self
                            .render
                            .hits
                            .iter()
                            .rev()
                            .find(|(rect, _)| rect.contains(point.into()))
                            .cloned()
                        {
                            match hit {
                                Hit::Agent(agent) => self.open_agent(agent),
                                Hit::Entry { index, toggles } => {
                                    self.focus = Pane::Content;
                                    self.select_entry(index);
                                    if toggles {
                                        let key = self.entries().get(index);
                                        let toggle = key.map(|entry| entry.key().clone());
                                        self.gesture = Gesture::Pressed { toggle };
                                    }
                                }
                                Hit::Menu(index) => {
                                    if let Some(menu) = self.menu.as_mut() {
                                        menu.point(index);
                                    }
                                    // Only the row clicked is chosen: a text page picks
                                    // nothing, and a stale hit misses.
                                    if self
                                        .menu
                                        .as_ref()
                                        .is_some_and(|menu| menu.selected() == index)
                                    {
                                        self.choose();
                                    }
                                }
                                Hit::Tab(tab) => self.set_tab(tab),
                                Hit::ExtensionTab(view) => self.select_extension(view),
                                Hit::Composer => self.focus = Pane::Composer,
                                Hit::Attachments => self.command(Command::Attachments),
                                Hit::Attention => self.activate_prompt(),
                                Hit::Sessions => self.command(Command::Sessions),
                                Hit::SessionTitle => self.command(Command::Rename),
                                Hit::Queue => self.command(Command::Queue),
                                Hit::PromptChoice(index) => {
                                    // A cancellation can arrive before stale hit geometry is redrawn.
                                    if self.prompts.is_empty() {
                                        return;
                                    }
                                    self.activate_prompt();
                                    if self.prompt_input().choice != index && self.multiple_pages()
                                    {
                                        self.invalidate_page();
                                    }
                                    self.prompt_input_mut().choice = index;
                                    self.set_page_editing(false);
                                    self.reveal_prompt();
                                }
                                Hit::ScopeField(index) => self.focus_scope(Some(index)),
                                Hit::Latest => {
                                    self.scroll_to(None);
                                    // The text-only overlay sits over selectable history.
                                    // Do not pin the viewport again by selecting beneath it.
                                    select_text = false;
                                }
                                Hit::Scrollbar => {
                                    self.gesture = Gesture::Thumb;
                                    self.scroll_to_track(point.1);
                                    select_text = false;
                                }
                                Hit::Page(toggle) => {
                                    self.focus = Pane::Content;
                                    self.gesture = Gesture::PressedPage(toggle);
                                    select_text = false;
                                }
                            }
                        }
                        if select_text && let Some(position) = self.text_position(point) {
                            // Hold a streaming reply still without replacing a pending jump.
                            if self.render.scroll().is_none() {
                                self.scroll_to(Some(self.scroll_offset()));
                            }
                            self.focus = Pane::Content;
                            self.selection =
                                crate::tui::render::Selection::new(&self.render.rows, position);
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        match std::mem::take(&mut self.gesture) {
                            // The last drag motion placed the head: the text under the
                            // pointer may have reflowed since. Copied once, on release.
                            Gesture::Dragging if let Some(text) = self.selected_text() => {
                                self.copy_text(text);
                            }
                            Gesture::Pressed { toggle: Some(key) }
                                if let Some((
                                    _,
                                    Hit::Entry {
                                        index,
                                        toggles: true,
                                    },
                                )) = (self.render.hits.iter())
                                    .rev()
                                    .find(|(rect, _)| rect.contains(point.into()))
                                    && (self.entries().get(*index))
                                        .is_some_and(|entry| entry.key() == &key) =>
                            {
                                self.select_entry(*index);
                                self.toggle();
                            }
                            Gesture::PressedPage(toggle)
                                if self.render.hits.iter().rev().any(|(rect, hit)| {
                                    rect.contains(point.into())
                                        && matches!(hit, Hit::Page(at) if *at == toggle)
                                }) =>
                            {
                                self.toggle_page(Some(toggle));
                            }
                            _ => {}
                        }
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                        if matches!(self.gesture, Gesture::Thumb) =>
                    {
                        self.scroll_to_track(point.1);
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                        if self.render.content_rect.contains(point.into())
                            && !matches!(self.gesture, Gesture::Released) =>
                    {
                        self.gesture = Gesture::Dragging;
                        if let Some(head) = self.text_position(point)
                            && let Some(selection) = &mut self.selection
                        {
                            selection.extend(&self.render.rows, head);
                        }
                    }
                    _ => {}
                }
            }
            Event::Resize(..) => {
                self.reveal_prompt();
            }
            _ => {}
        }
    }
    /// Scroll the view's top to where row `y` sits down the scrollbar track, which
    /// spans the whole history; its last row is the end.
    fn scroll_to_track(&mut self, y: u16) {
        let track = self.render.content_rect;
        let last = track.height.saturating_sub(1);
        let along = y.saturating_sub(track.y).min(last);
        let total = crate::tui::render::Track::of(self).total;
        let at = f64::from(along) / f64::from(track.height) * total;
        self.scroll_to_span((along < last).then_some(at));
    }
    pub(super) fn text_position(
        &self,
        point: (u16, u16),
    ) -> Option<crate::tui::render::TextPosition> {
        if !self.render.content_rect.contains(point.into()) {
            return None;
        }
        let row = (self.scroll_offset()
            + point.1.saturating_sub(self.render.content_rect.y) as usize)
            .min(self.render.rows.len().checked_sub(1)?);
        if !self.render.rows[row].selectable {
            return None;
        }
        Some(crate::tui::render::TextPosition {
            row,
            byte: self.render.rows[row].byte_at_column(point.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tui::composer::Submission;
    use ratatui::layout::Rect;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    /// A viewed session's notices are shown for the agent they concern, a saved
    /// child included.
    #[tokio::test]
    async fn viewed_child_notices_are_shown() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        let (children, _turns) = spawn_children(&mut app, &mut model, 1).await;
        let child = children[0].clone();
        shut_down(&app).await;

        let viewer = app.resume(session.id()).await;
        let viewed = viewer.clone();
        let prepared = prepared(viewer).await;
        let (tx, mut work) = mpsc::unbounded_channel();
        app = app.sibling(Some(prepared), app.sessions.clone(), tx);
        app.select(child.clone());
        app.notice("about the child");
        bounded(async {
            while unsaved(&app, &child).is_empty() {
                app.work(work.recv().await.expect("work channel is open"));
            }
        })
        .await;
        shutdown(&viewed).await;
        assert_eq!(unsaved(&app, &child), ["about the child"]);
    }

    #[tokio::test]
    async fn attachment_reads_do_not_leak_into_the_next_submission() {
        let (_root, mut app) = draft_fixture().await;
        let text = Attachment::Text {
            file: Some(PathBuf::from("fixture.txt")),
            content: "contents".into(),
        };
        let attachment = |app: &mut App| {
            app.reads.pending += 1;
            Work::File {
                draft: app.reads.ticket.clone(),
                result: Ok(text.clone()),
            }
        };
        let file = attachment(&mut app);
        app.info("Unrelated overlay", "Still the same draft".into());
        app.work(file);
        assert_eq!(app.editor.attachments(), [text.clone().into()]);
        app.editor.take();

        // Queue without starting a session: even a queued submission consumes its draft.
        app.queue_stopped = true;
        let stale = attachment(&mut app);
        app.submit("submitted".into());
        app.work(stale);
        assert!(app.editor.attachments().is_empty());
        let current = attachment(&mut app);
        app.work(current);
        assert_eq!(app.editor.attachments().len(), 1);

        // Reads begun for the original draft finish there during an edit.
        app.editor.take();
        let file = attachment(&mut app);
        let queued = app.queued_input(Submission {
            text: "queued replacement".into(),
            attachments: vec![png_attachment("image.png").await],
        });
        app.queue = VecDeque::from([queued]);
        app.command(Command::Queue);
        app.choose();
        app.work(file);
        assert_eq!(
            app.editor.attachments(),
            [png_attachment("image.png").await.into()]
        );
        app.discard_edit();
        assert_eq!(app.editor.attachments(), [text.into()]);
    }

    #[tokio::test]
    async fn stale_prompt_choice_hits_and_resizes_without_a_prompt_are_ignored() {
        let (_root, mut app, asks) = asking_fixture().await;
        let response = question(&mut app, &asks, "A question".into(), vec![]).await;
        let cell = Rect::new(0, 0, 1, 1);
        app.render.hits.push((cell, Hit::PromptChoice(0)));
        response.abort();
        observe_until(&mut app, |app| app.prompts.is_empty()).await;
        mouse(&mut app, cell, MouseEventKind::Down(MouseButton::Left));
        app.event(Event::Resize(80, 24));
        assert!(app.prompts.is_empty());
    }

    /// Text selected while a reply streams stays selected as its reasoning
    /// collapses, as more text arrives, as the reply settles, and through a
    /// resize: the selection follows its text, not its rows.
    #[tokio::test]
    async fn streamed_selection_survives_settling_and_resize() {
        use skyhook_display::provider::protocol::{AssistantItem, ItemKind};
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let (thought, text) = (
            "First thought\nSecond thought",
            "Alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima",
        );
        let full = format!("{text} mike");
        let asked = ask(app.viewer().unwrap(), "question");
        let turn = model.turn().await;
        let left = MouseButton::Left;
        let selection = |app: &App| app.selection.as_ref().map(|s| s.text().to_owned());
        // Press on the first cell of `from`, drag `past` cells beyond `to`'s
        // first, and release.
        let drag = |app: &mut App, from: &str, to: &str, past: u16| {
            let screen = draw(app);
            let cell = |word: &str| {
                (screen.lines().enumerate()).find_map(|(y, line)| {
                    let x = line[..line.find(word)?].chars().count();
                    Some(Rect::new(x as u16, y as u16, 1, 1))
                })
            };
            let (start, mut end) = (cell(from).unwrap(), cell(to).unwrap());
            end.x += past;
            mouse(app, start, MouseEventKind::Down(left));
            mouse(app, end, MouseEventKind::Drag(left));
            mouse(app, end, MouseEventKind::Up(left));
        };
        // A title selected while its reasoning streams, spinner and all.
        turn.delta("thinking", ItemKind::Reasoning, thought);
        observe_until(&mut app, |app| streamed(&app.snapshot, thought)).await;
        assert!(
            draw(&mut app).contains("Second thought"),
            "reasoning streams open"
        );
        drag(&mut app, "Reasoning", "Reasoning", 9);
        assert_eq!(app.clipboard.take().as_deref(), Some("Reasoning"));
        turn.delta("text", ItemKind::Text, text);
        observe_until(&mut app, |app| streamed(&app.snapshot, text)).await;
        assert!(
            !draw(&mut app).contains("Second thought"),
            "reasoning collapses"
        );
        assert_eq!(selection(&app).as_deref(), Some("Reasoning"));
        // Then text in the reply, with more streaming after it.
        drag(&mut app, "bravo", "kilo", 0);
        let selected = "bravo charlie delta echo foxtrot golf hotel india juliet ";
        assert_eq!(app.clipboard.take().as_deref(), Some(selected));
        let streaming = app.selection.as_ref().unwrap().rows();
        turn.delta("text", ItemKind::Text, " mike");
        observe_until(&mut app, |app| streamed(&app.snapshot, &full)).await;
        draw(&mut app);
        assert_eq!(selection(&app).as_deref(), Some(selected));
        turn.end(vec![
            AssistantItem::reasoning("thinking", 0, thought, None),
            AssistantItem::text("text", 1, &full),
        ]);
        bounded(asked).await.unwrap().unwrap();
        observe_seen_until(&mut app, |_, seen| count(seen, answered) > 0).await;
        let settled = draw_buffer(&mut app);
        assert_eq!(selection(&app).as_deref(), Some(selected));
        let color = crate::tui::theme::theme().ui.selected;
        // The selected cells of the transcript, in reading order.
        let highlighted = |app: &App, buffer: &ratatui::buffer::Buffer| {
            let area = app.render.content_rect;
            let cells = area.rows().flat_map(|row| row.columns());
            let cells = cells.map(|position| &buffer[position]);
            let selected = cells.filter(|cell| cell.bg == color);
            selected.map(|cell| cell.symbol()).collect::<String>()
        };
        assert_eq!(highlighted(&app, &settled), selected);
        app.event(Event::Resize(40, 24));
        let resized = draw_sized_buffer(&mut app, 40, 24);
        assert_eq!(selection(&app).as_deref(), Some(selected));
        assert_ne!(app.selection.as_ref().unwrap().rows(), streaming);
        assert_eq!(highlighted(&app, &resized), selected);
        assert!(app.clipboard.is_none() && app.toast.is_some());
    }

    /// Releasing a drag copies just the selected text and reports how many
    /// characters were sent; a plain click copies nothing.
    #[tokio::test]
    async fn message_drag_selects_and_copies_only_the_requested_text_including_unicode() {
        use skyhook_display::provider::protocol::AssistantItem;
        let (_root, mut app, mut model, _session) = played_fixture().await;
        let (ascii, unicode) = ("bravo", "e\u{301}界🙂");
        let text = |first, second| format!("Alpha **{first}** omega\n\nAlpha **{second}** omega");
        let answer = vec![AssistantItem::text("drag", 0, text(unicode, ascii))];
        exchange(&mut app, &mut model, &text(ascii, unicode), answer).await;
        let buffer = draw_buffer(&mut app);
        let rows = (0..24).filter_map(|y| {
            let row = (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            row.find("Alpha ").map(|x| (x as u16 + 6, y))
        });
        let (user, agent) = (model::Surface::User, model::Surface::Agent);
        let cases = [
            (user, ascii),
            (user, unicode),
            (agent, unicode),
            (agent, ascii),
        ];
        let rows: Vec<_> = rows.collect();
        assert_eq!(rows.len(), cases.len());
        for ((surface, word), (x, y)) in cases.into_iter().zip(rows.iter().copied()) {
            // Both words occupy five cells; drag backwards as well as forwards.
            let (start, end) = if surface == user {
                (x + 5, x)
            } else {
                (x, x + 5)
            };
            let left = MouseButton::Left;
            for (column, kind) in [
                (start, MouseEventKind::Down(left)),
                (end, MouseEventKind::Drag(left)),
                (end, MouseEventKind::Up(left)),
            ] {
                mouse(&mut app, Rect::new(column, y, 1, 1), kind);
            }
            let selected = draw_buffer(&mut app);
            let color = crate::tui::theme::theme().ui.selected;
            // Terminals paint wide characters from their leading cell; Ratatui's
            // backend diff skips their continuation cells.
            let mut column = x;
            while column < x + 5 {
                assert_eq!(selected[(column, y)].bg, color);
                let symbol = selected[(column, y)].symbol();
                column += unicode_width::UnicodeWidthStr::width(symbol).max(1) as u16;
            }
            assert_ne!(selected[(x - 1, y)].bg, color);
            assert_ne!(selected[(x + 5, y)].bg, color);
            // The unicode word is four characters in ten bytes.
            let chars = word.chars().count();
            let toast = format!("Copied {chars} chars to clipboard");
            assert_eq!(app.clipboard.take().as_deref(), Some(word));
            assert_eq!(app.toast.take().map(|(toast, _)| toast), Some(toast));
            chord(&mut app, KeyCode::Char('y'));
            assert_eq!(app.clipboard.take().as_deref(), Some(word));
        }
        app.toast = None;
        app.clipboard = Some("earlier".into());
        let (x, y) = rows.last().copied().unwrap();
        click(&mut app, Rect::new(x, y, 1, 1));
        assert!(app.selection.as_ref().is_some_and(|selection| {
            let (anchor, head) = selection.rows();
            anchor == head
        }));
        assert_eq!(app.clipboard.as_deref(), Some("earlier"));
        assert!(app.toast.is_none());
    }

    /// Pressing, dragging and releasing in the inspector leave its rows where
    /// they are, following or scrolled; the keyboard still reveals the row it
    /// selects.
    #[tokio::test]
    async fn inspector_selection_keeps_the_scroll_offset() {
        let (_root, mut app) = fixture().await;
        for index in 0..40 {
            app.local_notice(format!("Message number {index} with some text"));
        }
        draw(&mut app);
        let left = MouseButton::Left;
        for scroll in [None, Some(5)] {
            app.scroll_to(scroll);
            draw(&mut app);
            let offset = app.scroll_offset();
            let content = app.render.content_rect;
            let (from, to) = (
                Rect {
                    x: content.x + 4,
                    y: content.y + 3,
                    ..content
                },
                Rect {
                    x: content.x + 10,
                    y: content.y + 6,
                    ..content
                },
            );
            for (rect, kind) in [
                (from, MouseEventKind::Down(left)),
                (to, MouseEventKind::Drag(left)),
                (to, MouseEventKind::Up(left)),
            ] {
                mouse(&mut app, rect, kind);
                draw(&mut app);
                assert_eq!(app.scroll_offset(), offset, "{scroll:?} {kind:?}");
            }
            assert!(app.clipboard.take().is_some());
        }
        app.select_entry(0);
        key(&mut app, KeyCode::Down, M::NONE);
        let row = app.selected_entry().unwrap();
        assert!(row > 0);
        assert_eq!(Some(app.scroll_offset()), app.render.rows.entry_start(row));
    }

    /// A drag across a soft wrap spans no source text: releasing it leaves the
    /// clipboard and toast untouched.
    #[tokio::test]
    async fn an_empty_drag_copies_nothing() {
        let (_root, mut app) = fixture().await;
        app.local_notice("word ".repeat(40));
        draw(&mut app);
        let content = app.render.content_rect;
        let (end, start) = (
            Rect::new(content.right() - 2, content.y, 1, 1),
            Rect::new(content.x, content.y + 1, 1, 1),
        );
        app.clipboard = Some("earlier".into());
        let left = MouseButton::Left;
        mouse(&mut app, end, MouseEventKind::Down(left));
        mouse(&mut app, start, MouseEventKind::Drag(left));
        mouse(&mut app, start, MouseEventKind::Up(left));
        assert!(app.selection.as_ref().is_some_and(|selection| {
            let (anchor, head) = selection.rows();
            anchor == head && selection.text().is_empty()
        }));
        assert_eq!(app.clipboard.as_deref(), Some("earlier"));
        assert!(app.toast.is_none());
    }
}
