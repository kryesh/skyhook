//! Commands, from the palette, a shortcut or a typed `/command`.
use super::line::Ask;
use super::menus::{ConfirmAction, Item, MenuKind};
use crate::tui::app::{App, HostRequest, Operation, Pane, Work};
use crate::tui::commands::{COMMANDS, Command};
use crate::tui::model::MAX_LOADS;
use crate::tui::model::{self, OutputStore, Tab, View};
use futures_util::StreamExt;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::product::RootMode;
use skyhook_display::{Continue, Listed, Output};

impl App {
    pub fn command_available(&self, command: Command) -> bool {
        match command {
            Command::Mode => self.catalog().profile.root_mode != RootMode::Fixed,
            Command::Approvals => self.approvals().is_some(),
            Command::Scope => self.scope_editable(),
            _ => true,
        }
    }

    pub fn command(&mut self, command: Command) {
        if !self.command_available(command) {
            return;
        }
        match command {
            Command::Commands => {
                let palette = COMMANDS.iter().filter(|spec| {
                    spec.palette && self.command_available(spec.command)
                });
                let items: Vec<_> = palette.map(|spec| {
                    let binding = spec.command.binding().unwrap_or_default();
                    Item::columned(spec.command, spec.label, "", vec![binding])
                }).collect();
                self.open("Commands", MenuKind::Commands(items));
            }
            Command::Model => {
                let catalog = self.catalog();
                // A delegation marked with the model it starts on.
                let items: Vec<_> = catalog.by_recency(&self.prefs.saved.borrow().recent)
                    .into_iter()
                    .map(|listed| match listed {
                        Listed::Delegation(name, delegation) => {
                            let detail = format!("delegation · {}", delegation.model);
                            Item::new(listed.choice(), name.as_str(), detail)
                        }
                        Listed::Model(name, model) => {
                            Item::new(listed.choice(), name.to_string(), model.served.clone())
                        }
                    })
                    .collect();
                let selected = items.iter().position(|item| Some(&item.value) == self.choice.as_ref());
                self.open("Model", MenuKind::Models(items));
                self.menu.as_mut().unwrap().select(selected.unwrap_or(0));
            }
            Command::Mode => {
                let catalog = self.catalog();
                let items: Vec<_> = catalog
                    .modes
                    .iter()
                    .map(|(name, mode)| {
                        let capabilities = mode.capabilities.iter().map(|c| c.as_str());
                        let capabilities = capabilities.collect::<Vec<_>>().join(" ");
                        Item::new(name.clone(), name.as_str(), capabilities)
                    })
                    .collect();
                let selected = items.iter().position(|item| item.value == self.mode);
                self.open("Mode", MenuKind::Modes(items));
                self.menu.as_mut().unwrap().select(selected.unwrap_or(0));
            }
            Command::Approvals => {
                let draft = matches!(self.phase, super::Phase::Draft { .. });
                let items: Vec<_> = [ApprovalMode::Ask, ApprovalMode::Allow]
                    .into_iter().map(|mode| Item::new(mode, mode.label(), mode.explanation(draft))).collect();
                let current = self.approvals();
                let selected = items.iter().position(|item| Some(item.value) == current);
                self.open("Approvals · this live session · all viewers", MenuKind::Approvals(items));
                self.menu.as_mut().unwrap().select(selected.unwrap_or(0));
            }
            Command::Agents => self.open("Agents", MenuKind::Agents(self.agent_items())),
            Command::Inspect => {
                self.focus = Pane::Content;
                self.panel = super::extensions::Shown::Transcript;
                self.tab = Tab::Conversation;
            }
            Command::PreviousTab | Command::NextTab => {
                self.cycle_tab(command == Command::PreviousTab);
            }
            Command::HalfPageUp | Command::HalfPageDown => {
                let half = self.render.content_rect.height as isize / 2;
                self.scroll(if command == Command::HalfPageUp { -half } else { half });
            }
            Command::Top if self.page_frame() => self.scroll(isize::MIN / 2),
            Command::Bottom if self.page_frame() => self.scroll(isize::MAX / 2),
            Command::Top => self.scroll_to_span(Some(0.0)),
            Command::Bottom => self.scroll_to(None),
            Command::PreviousAgent | Command::NextAgent => {
                self.step_agent(command == Command::PreviousAgent);
            }
            Command::Details => {
                self.details.toggle();
                if self.details {
                    self.views.clear_collapsed();
                }
            }
            Command::Copy => self.copy(),
            Command::CancelJob => {
                let row = self.selected_entry();
                let job = row.and_then(|row| self.entries()[row].job_id());
                let held = &self.snapshot.jobs;
                let running = |job: &_| held.get(job).is_some_and(|job| !job.state.is_terminal());
                if let Some(job) = job.filter(running) {
                    self.confirm(ConfirmAction::CancelJob(job));
                }
            }
            Command::Attention => self.activate_prompt(),
            Command::Scope => self.focus_scope(None),
            Command::Resume => {
                self.discard_edit();
                let resumed = self.queue_stopped && !self.queue.is_empty();
                self.queue_stopped = false;
                self.deliver_queue();
                self.toast(match resumed {
                    true => "Queued input resumed",
                    false => "No queued input to resume",
                });
            }
            Command::Retry => self.retry(),
            Command::Queue => self.open(
                "Queued prompts · Enter edit · Delete remove",
                MenuKind::Queue(self.queue_items()),
            ),
            Command::Attachments => self.open(
                "Attachments · Enter inspect · Delete remove",
                MenuKind::Attachments(self.attachment_items()),
            ),
            Command::New => self.host = Some(HostRequest::New),
            Command::Close => {
                if self.stopping() {
                    return;
                }
                if self.active_work() {
                    self.confirm(ConfirmAction::CloseSession);
                } else {
                    self.shutdown();
                }
            }
            Command::Exit => {
                let working = self.active_work() || self.peers.iter().any(|peer| peer.working);
                // Work stops with the terminal only where its sessions are rooted.
                if working && self.drafts.rooting.stops() {
                    self.confirm(ConfirmAction::Exit);
                } else {
                    self.host = Some(HostRequest::Quit);
                }
            }
            Command::Child => self.tree_child(),
            Command::Parent => self.tree_parent(),
            Command::Sessions => self.open_sessions(),
            Command::Rename => self.rename_session(),
            Command::Files => self.open_files(None),
            Command::Sidebar => self.prefs.toggle_sidebar(),
            Command::Export => self.export(),
            Command::Help => self.info(
                &format!("{} help", self.catalog().profile.display_name),
                format!(
                    concat!(
                        "{}\n\n",
                        "Tab / Shift+Tab: next/previous mode in the composer, row in the tree or conversation; click a pane to focus it\n",
                        "Enter: send / queue / expand\n",
                        "Alt+Enter / Ctrl+J: newline\n",
                        "PageUp / PageDown: scroll\n",
                        "Ctrl+A/E: line start/end; Ctrl+W: delete word; Ctrl+U/K: delete to line boundary\n",
                        "Ctrl+- / Ctrl+.: undo/redo\n\n",
                        "Footer: session output · total input (uncached) · reported context (current/capacity)\n",
                        "Context belongs to the selected agent and includes system, tools and runtime state.\n",
                        "Messages always go to {}, including while viewing a child.\n",
                        "Model and mode changes apply from the next submitted message, or from continuing a failed root turn. Instruction changes apply to new sessions.\n",
                        "Mouse: click agent or tool, scroll, drag text to copy it.\n",
                        "The workspace and session ID are plain text; use terminal selection to copy them.\n",
                        "Copy message uses the terminal clipboard (OSC 52).",
                    ),
                    crate::tui::commands::help(), self.catalog().profile.name()
                ),
            ),
        }
        if matches!(command, Command::Inspect | Command::Details) {
            self.invalidate_content();
        }
        self.dirty = true;
    }

    pub(super) fn retry(&mut self) {
        if self.needs_mode() {
            return;
        }
        let viewed = self.snapshot.phase == skyhook_display::session::SessionPhase::Viewing;
        let retryable = self.snapshot.offers_continue();
        if self.creating() || self.stopping() {
            self.toast("No failed or interrupted turns to retry");
            return;
        }
        // Rows the session refused are sent again too, to join what it holds.
        let resumed = self.resume_stopped_queue();
        if !retryable {
            return self.toast(match resumed {
                true => "Queued input resumed",
                false => "No failed or interrupted turns to retry",
            });
        }
        if self.viewer().is_none() {
            return;
        }
        // Only own a new root operation if the old one has already ended.
        // Resuming suspended children must leave a waiting parent alone.
        let operation = if !self.owns_root() && (viewed || self.root_interrupted()) {
            self.claim_root(super::lifecycle::Claim::Asked);
            Operation::Owned
        } else {
            Operation::Joined
        };
        // A pending model or mode choice is otherwise captured only by a submitted
        // message. Forward it here too: a refusal repeats deterministically
        // on the same model, so "swap then continue" must actually swap.
        let selection = self.draft_selection();
        self.toast("Continue requested");
        let request = Continue {
            choice: selection.choice,
            mode: selection.mode,
        };
        self.ask(Ask::Continue { request, operation });
    }

    /// Export the selected agent's conversation with every detail: its whole
    /// transcript read page by page, then the output of each job card the app does not
    /// hold, written off the event loop from copies of what the app holds now. It is
    /// work in hand until it reports.
    fn export(&mut self) {
        let Some(viewer) = self.viewer().cloned() else {
            self.toast("No session to export yet");
            return;
        };
        let agent = self.selected.clone();
        let mut loaded = self.outputs.loaded();
        let (live, mut projection) = (self.snapshot.clone(), self.projection.clone());
        let today = self.clock.day();
        let label = agent.label().replace(':', "-");
        // In the session's directory in this terminal's workspace, which holds its journal
        // unless a server keeps it.
        let directory = crate::workspace::sessions(&self.workspace);
        let directory = directory.join(viewer.facts().id.to_string());
        let path = directory.join(format!("conversation-{label}.md"));
        let (tx, exporting) = (self.tx.clone(), self.tasks.clone());
        let catalog = self.catalog().clone();
        tokio::spawn(async move {
            let (window, read) = match super::pages::whole(&viewer, &agent).await {
                Ok(whole) => whole,
                Err(error) => {
                    let _ = tx.send(Work::Toast(error.to_string()));
                    return;
                }
            };
            let (mut held, mut unread) = (Vec::new(), Vec::new());
            let jobs: std::collections::HashSet<_> = read.iter().map(|job| job.id).collect();
            projection.read(read);
            for job in jobs {
                match loaded.remove(&job) {
                    Some(output) => held.push((job, output)),
                    None => unread.push(job),
                }
            }
            let loads = futures_util::stream::iter(unread).map(|job| {
                let output = viewer.call(Output::whole(job));
                async move { (job, output.await) }
            });
            let read = loads.buffer_unordered(MAX_LOADS).collect::<Vec<_>>().await;
            let outputs: OutputStore = held.into_iter().chain(read).collect();
            let write = move || {
                let view = model::EntryView {
                    agent: &window.agent,
                    tab: Tab::Conversation,
                    view: &View::default(),
                    all_details: true,
                    today,
                    scope: None,
                };
                let inputs = model::Inputs {
                    live: &live,
                    window: &window,
                    projection: &projection,
                    presentation: view,
                    outputs: &outputs,
                    unsaved: &[],
                    catalog: &catalog,
                };
                let entries = model::entries(inputs, true);
                let text = entries.iter().map(|entry| entry.text());
                std::fs::create_dir_all(&directory)
                    .and_then(|()| std::fs::write(&path, text.collect::<Vec<_>>().join("\n\n")))
                    .map(|_| format!("Exported {}", path.display()))
            };
            let message = match tokio::task::spawn_blocking(write).await {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
            };
            drop(exporting);
            let _ = tx.send(Work::Toast(message));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tui::app::tests::{ask, call, observe_until, played_fixture};
    use crossterm::event::{KeyCode, KeyModifiers as M};
    use skyhook_base::job::JobId;
    use skyhook_display::session::SessionEvent;

    /// A terminal failure, unlike a refused connection, which retries.
    fn rejected() -> skyhook_display::provider::ProviderError {
        skyhook_display::provider::ProviderErrorKind::Authentication
            .error("fixture credentials rejected")
    }

    /// A burst of sidebar toggles saves the last setting;
    /// an odd count ends hidden, unlike the default.
    #[tokio::test]
    async fn rapid_sidebar_toggles_leave_the_newest_saved() {
        let (_root, mut app) = draft_fixture().await;
        app.persist_preferences();
        for _ in 0..15 {
            app.command(Command::Sidebar);
        }
        assert!(!prefs_saved(&app).await.sidebar);
    }

    #[tokio::test]
    async fn retry_children_without_selection_preserves_the_waiting_root_operation() {
        let (_root, mut app, mut model, session) = played_fixture().await;
        app.persist_preferences();
        // The root's foreground child has failed once the root's turn answers, so
        // retry finds it failed.
        let delegated = ask(app.viewer().unwrap(), "delegate");
        let task = serde_json::json!({"prompt": "Fail against the fixture provider"});
        model
            .turn()
            .await
            .end(vec![call("agent", "agent", task, 0)]);
        model.turn().await.fail(rejected());
        model.turn().await.answer("done");
        bounded(delegated).await.unwrap().unwrap();
        let created = |record: &skyhook_display::session::EventRecord| match &record.event {
            SessionEvent::JobCreated { job, spec, .. } if spec.tool == "agent" => Some(*job),
            _ => None,
        };
        let child: JobId = observe_seen_find(&mut app, |_, seen| {
            seen.iter().find_map(|record| created(record))
        })
        .await;
        let failed = |record: &skyhook_display::session::EventRecord| {
            matches!(record.event, SessionEvent::JobFinished {
                job, state: skyhook_display::job::JobEnd::Failed, ..
            } if job == child)
        };
        observe_seen_until(&mut app, |_, seen| seen.iter().any(|record| failed(record))).await;
        let mut updates = session.store().observe().updates;
        let root = session.root_agent().clone();
        let waiting = skyhook_display::session::ObservedActivity {
            state: skyhook_display::session::AgentActivity::WaitingChildren,
            since: 0,
            queued: Vec::new(),
            held: false,
        };
        app.snapshot.activity.insert(root.clone(), waiting.clone());
        assert_eq!(app.selected, root);
        app.claim_root(super::super::lifecycle::Claim::Asked);
        let mut rx = capture_work(&mut app);
        assert!(app.busy());

        app.command(Command::Retry);
        model.turn().await.fail(rejected());
        crate::tests::bounded(async {
            loop {
                let update = updates.recv().await.unwrap();
                if matches!(&update.event, skyhook_display::session::RuntimeEvent::Record(record) if failed(record)) {
                    break;
                }
            }
        })
        .await;
        let continued = bounded(async {
            loop {
                match rx.recv().await.unwrap() {
                    work @ Work::Continued { .. } => break work,
                    work => app.work(work),
                }
            }
        })
        .await;
        assert!(matches!(
            continued,
            Work::Continued {
                operation: Operation::Joined,
                result: Ok(Some(_)),
            }
        ));
        // The continue joined the root's operation rather than running the root, and
        // neither replaces nor finishes it.
        app.work(continued);
        assert!(app.owns_root());
        assert_eq!(app.snapshot.activity.get(&root), Some(&waiting));
        assert_eq!(prefs_saved(&app).await.last, None);
        session.shutdown().await.unwrap();
    }

    /// On a viewed session /retry asks the runtime, which activates it and alone
    /// knows whether anything resumes: here nothing does, and it says so.
    #[tokio::test]
    async fn retry_on_a_viewed_session_reaches_the_runtime() {
        use skyhook_display::session::SessionPhase;
        let (_root, app, _model, session) = played_fixture().await;
        shut_down(&app).await;
        let viewer = app.resume(session.id()).await;
        let viewed = viewer.clone();
        let prepared = prepared(viewer).await;
        let (tx, mut work) = tokio::sync::mpsc::unbounded_channel();
        let mut app = app.sibling(Some(prepared), app.sessions.clone(), tx);
        app.persist_preferences();
        assert_eq!(app.snapshot.phase, SessionPhase::Viewing);
        app.command(Command::Retry);
        bounded(async {
            loop {
                match work.recv().await.unwrap() {
                    Work::Continued { result, .. } => break assert!(result.is_ok()),
                    work => app.work(work),
                }
            }
        })
        .await;
        let nothing = "Nothing to continue: no retained turn is failed or interrupted";
        assert_eq!(prefs_saved(&app).await.last, None);
        let records = journal(&viewed).await;
        assert!(records.iter().any(|record| matches!(
            &record.event,
            SessionEvent::Status { message } if message == nothing
        )));
        shutdown(&viewed).await;
    }

    #[tokio::test]
    async fn command_menu_shows_default_shortcuts_separately_and_searchably() {
        let (_root, mut app) = draft_fixture().await;
        // The fixture's factory has no form, so `Edit scope` is not on offer.
        let offered: Vec<_> = COMMANDS
            .iter()
            .filter(|spec| spec.palette && app.command_available(spec.command))
            .collect();
        app.command(Command::Commands);
        let menu = app.menu.as_mut().unwrap();
        let MenuKind::Commands(items) = menu.kind.clone() else {
            panic!("command menu")
        };
        for (command, label, shortcut) in [
            (Command::New, "New session", "Ctrl+X N"),
            (
                Command::Resume,
                "Resume queued input with original choices",
                "",
            ),
        ] {
            let item = items.iter().find(|item| item.value == command).unwrap();
            assert_eq!(
                (item.label.as_str(), item.columns.as_slice()),
                (label, &[shortcut.to_owned()][..])
            );
        }
        for (query, expected) in [
            ("CTRL+X N", Command::New),
            ("new SESSION", Command::New),
            ("ctrl+x m", Command::Model),
            ("attention", Command::Attention),
            ("/ATTENTION", Command::Attention),
            ("retry", Command::Retry),
            ("sessions", Command::Sessions),
            ("agents", Command::Agents),
            ("exit", Command::Exit),
        ] {
            menu.filter(|input| input.set(query.into()));
            let filtered = menu.filtered();
            assert_eq!(filtered.len(), 1, "query: {query}");
            assert_eq!(items[filtered[0].index].value, expected);
        }
        menu.filter(|input| input.set("/models".into()));
        assert_eq!(items[menu.filtered()[0].index].value, Command::Model);
        for spec in offered {
            menu.filter(|input| input.set(spec.command.to_string()));
            assert_eq!(items[menu.filtered()[0].index].value, spec.command);
        }
        // Typing a command id runs that command.
        app.menu = None;
        app.queue_stopped = true;
        key(&mut app, KeyCode::Char('/'), M::NONE);
        let typed: Vec<_> = "resume".chars().map(KeyCode::Char).collect();
        press(&mut app, &typed);
        key(&mut app, KeyCode::Enter, M::NONE);
        assert!(!app.queue_stopped);
        assert!(app.menu.is_none());
    }

    /// The approvals menu marks the session's mode, and what it chooses becomes the mode,
    /// which the menu then marks.
    #[tokio::test]
    async fn the_approvals_menu_marks_the_current_mode() {
        let (_root, mut app) = fixture().await;
        let marked = |app: &mut App| {
            app.command(Command::Approvals);
            let menu = app.menu.as_ref().unwrap();
            let MenuKind::Approvals(items) = &menu.kind else {
                panic!("the approvals menu")
            };
            items[menu.selected_index().unwrap()].value
        };
        assert_eq!(marked(&mut app), ApprovalMode::Ask);
        app.menu.as_mut().unwrap().select(1);
        app.choose();
        let allowed = Some(ApprovalMode::Allow);
        observe_until(&mut app, |app| app.snapshot.views.approvals == allowed).await;
        assert_eq!(marked(&mut app), ApprovalMode::Allow);
        shutdown(app.viewer().unwrap()).await;
    }

    /// An export holds the output of every job, including those never shown, and is
    /// written in the terminal's workspace when the session's journal is not there, as a
    /// tethered terminal's is not.
    #[tokio::test]
    async fn export_loads_the_output_of_jobs_never_shown() {
        let (_root, mut app) = approving_fixture().await;
        let viewer = app.viewer().unwrap().clone();
        // The command never spells out what it prints, which only its output holds.
        run_script(
            &mut app,
            "return await tool.exec({command: \"printf 'out%s' put-exported\"});",
        )
        .await;
        let mut work = capture_work(&mut app);
        let elsewhere = tempfile::tempdir().unwrap();
        app.workspace = elsewhere.path().into();
        app.command(Command::Export);
        assert!(!app.settled(), "an export in flight keeps the session");
        let Work::Toast(message) = recv(&mut work).await else {
            panic!("the export reports where it wrote");
        };
        let path = message.strip_prefix("Exported ").expect(&message);
        assert!(
            std::path::Path::new(path).starts_with(elsewhere.path()),
            "{path}"
        );
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("output-exported"), "{text}");
        assert!(app.settled());
        shutdown(&viewer).await;
    }
}
