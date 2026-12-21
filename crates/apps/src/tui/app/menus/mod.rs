//! Palettes over the conversation, one module per kind that needs more than a row.
use super::{App, HostRequest, QueuedInputId, Viewport, Work};
use crate::text::brief;
use crate::tui::commands::Command;
use crate::tui::editor::{Editor, TextField};
use crate::tui::format;
use crate::tui::model::Ticket;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers as M};
use skyhook_base::job::JobId;
use skyhook_display::CancelJob;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::identity::AgentId;
use skyhook_display::interaction::ApprovalMode;
use skyhook_display::session::SessionTitle;
use std::path::PathBuf;
use tokio_util::task::AbortOnDropHandle;

mod draft;
mod files;
mod sessions;

pub use draft::DraftItem;
pub use sessions::{SavedStatus, SessionRef};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MenuId(u64);

// Only asynchronous menu kinds can cross the Work boundary. A completion names
// the menu it was loaded for and only fills that menu while it is still the open
// one of the same kind.
pub enum MenuLoaded {
    Sessions(MenuId, Result<Vec<Item<SessionRef>>, String>),
    Files(MenuId, Vec<Item<PathBuf>>),
}

#[derive(Clone)]
pub enum ConfirmAction {
    Exit,
    CloseSession,
    CancelJob(JobId),
}
impl ConfirmAction {
    /// The action comes first, so it survives a clipped title.
    fn question(
        &self,
        session: Option<&SessionTitle>,
        profile: &skyhook_display::product::Profile,
    ) -> String {
        match (self, session) {
            (Self::Exit, _) => format!("Quit {}?", profile.display_name),
            (Self::CloseSession, Some(title)) => {
                format!("Close session {}?", brief(&title.text, super::TITLE_CHARS))
            }
            (Self::CloseSession, None) => "Close this session?".into(),
            (Self::CancelJob(id), _) => format!("Cancel job {id}?"),
        }
    }
    /// What saying yes does that the question does not ask.
    fn consequence(&self) -> &'static str {
        match self {
            Self::Exit => "stops running work in this terminal's sessions",
            Self::CloseSession => "stops running work in this session",
            Self::CancelJob(_) => "",
        }
    }
}
#[derive(Clone)]
pub enum ConfirmChoice {
    Yes(ConfirmAction),
    No,
}
/// How a menu sits over the conversation.
pub enum MenuLayout<'a> {
    /// The conversation's height, under a line that filters its rows.
    Filtered(&'a Editor),
    /// Only as tall as its few rows, which are not filtered.
    Compact,
}

impl MenuLayout<'_> {
    pub fn help(&self) -> &'static str {
        match self {
            Self::Filtered(_) => "↑↓ select · Enter open · Esc return",
            Self::Compact => "↑↓ select · Enter choose · Esc cancel",
        }
    }
    pub fn query(&self) -> &str {
        match self {
            Self::Filtered(input) => input.text(),
            Self::Compact => "",
        }
    }
}
/// How strongly a menu row is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Emphasis {
    #[default]
    Normal,
    Strong,
}
/// A menu row. Its text is cleaned once, so it measures as it paints.
#[derive(Clone)]
pub struct Item<T> {
    pub value: T,
    pub label: String,
    /// Searchable metadata, rendered separately from the label.
    pub detail: String,
    /// Searchable metadata aligned at the right edge, such as a shortcut or a
    /// time. Short of room, the leftmost goes first.
    pub columns: Vec<String>,
    pub emphasis: Emphasis,
    /// The label, detail and columns lowercased once, for filtering on every key.
    search: String,
}
impl<T> Item<T> {
    pub(super) fn new(value: T, label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::columned(value, label, detail, Vec::new())
    }

    pub(super) fn columned(
        value: T,
        label: impl Into<String>,
        detail: impl Into<String>,
        columns: Vec<String>,
    ) -> Self {
        let (label, detail) = (format::clean(&label.into()), format::clean(&detail.into()));
        let columns: Vec<_> = columns.iter().map(|value| format::clean(value)).collect();
        let search = format!("{label} {detail} {}", columns.join(" ")).to_lowercase();
        Self {
            value,
            label,
            detail,
            columns,
            emphasis: Emphasis::Normal,
            search,
        }
    }

    fn emphasized(self, emphasis: Emphasis) -> Self {
        Self { emphasis, ..self }
    }
}

#[derive(Clone)]
pub enum MenuKind {
    Commands(Vec<Item<Command>>),
    Models(Vec<Item<ModelChoice>>),
    Modes(Vec<Item<ModeName>>),
    Approvals(Vec<Item<ApprovalMode>>),
    Agents(Vec<Item<AgentId>>),
    Sessions(Vec<Item<SessionRef>>),
    /// Workspace files, the originating draft, and the composer offset just after the `@` that opened
    /// the picker. A chosen file replaces that `@`; cancelling keeps it.
    Files(Vec<Item<PathBuf>>, Ticket, Option<usize>),
    Attachments(Vec<Item<DraftItem>>),
    Queue(Vec<Item<QueuedInputId>>),
    Confirm(Vec<Item<ConfirmChoice>>),
    Info(Vec<Item<()>>),
}
/// Rendering and filtering borrow only presentation data; selection stays typed.
pub struct ItemRef<'a> {
    pub index: usize,
    pub label: &'a str,
    pub detail: &'a str,
    pub columns: &'a [String],
    pub emphasis: Emphasis,
    pub search: &'a str,
}
impl MenuKind {
    fn row(&self, index: usize) -> Option<ItemRef<'_>> {
        fn at<T>(items: &[Item<T>], index: usize) -> Option<ItemRef<'_>> {
            let item = items.get(index)?;
            Some(ItemRef {
                index,
                label: &item.label,
                detail: &item.detail,
                columns: &item.columns,
                emphasis: item.emphasis,
                search: &item.search,
            })
        }
        match self {
            Self::Commands(items) => at(items, index),
            Self::Models(items) => at(items, index),
            Self::Modes(items) => at(items, index),
            Self::Approvals(items) => at(items, index),
            Self::Agents(items) => at(items, index),
            Self::Sessions(items) => at(items, index),
            Self::Files(items, ..) => at(items, index),
            Self::Attachments(items) => at(items, index),
            Self::Queue(items) => at(items, index),
            Self::Confirm(items) => at(items, index),
            Self::Info(items) => at(items, index),
        }
    }

    fn rows(&self) -> impl Iterator<Item = ItemRef<'_>> {
        (0..).map_while(|index| self.row(index))
    }

    pub fn items(&self) -> Vec<ItemRef<'_>> {
        self.rows().collect()
    }

    /// Only menus whose rows change while open need a selection key.
    fn same(&self, i: usize, previous: &Self, j: usize) -> bool {
        match (self, previous) {
            (Self::Agents(a), Self::Agents(b)) => a[i].value == b[j].value,
            (Self::Attachments(a), Self::Attachments(b)) => a[i].value == b[j].value,
            (Self::Queue(a), Self::Queue(b)) => a[i].value == b[j].value,
            (Self::Sessions(a), Self::Sessions(b)) => match (a[i].value, b[j].value) {
                (SessionRef::Saved(id, _), SessionRef::Saved(old, _)) => id == old,
                (SessionRef::Live(key), SessionRef::Live(old)) => key == old,
                _ => false,
            },
            _ => false,
        }
    }
}
pub struct Menu {
    pub id: MenuId,
    pub title: String,
    pub kind: MenuKind,
    /// What filters the rows, while the kind is filtered.
    filter: Editor,
    /// Indices in display order, updated when the rows or the query change.
    matches: Vec<usize>,
    /// The highlighted row among the filtered ones.
    selected: usize,
    /// The filtered rows in view. Each draw moves them only as far as it must
    /// to show the selection, so a pointer, which only selects rows in view,
    /// never moves them, while the keyboard, filtering and a shorter viewport do.
    view: Viewport,
    /// What hands it its rows again as what they show changes, while it is open.
    following: Option<AbortOnDropHandle<()>>,
}
impl Menu {
    fn new(id: MenuId, title: String, kind: MenuKind) -> Self {
        Self {
            id,
            title,
            matches: kind.rows().map(|row| row.index).collect(),
            kind,
            filter: Editor::default(),
            selected: 0,
            view: Viewport::default(),
            following: None,
        }
    }

    /// Replace the rows of an open menu, keeping the selected value selected.
    fn replace_items(&mut self, kind: MenuKind) {
        let index = self.selected_index();
        let previous = std::mem::replace(&mut self.kind, kind);
        self.refilter();
        if let Some(j) = index {
            self.selected = self
                .matches
                .iter()
                .position(|&i| self.kind.same(i, &previous, j))
                .unwrap_or(0);
        }
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Select a filtered row, which the next draw scrolls into view.
    pub fn select(&mut self, index: usize) {
        self.selected = index;
    }

    /// Select the filtered row under the pointer, leaving the rows in view where
    /// they are. Returns whether the selection changed.
    pub fn point(&mut self, index: usize) -> bool {
        let changed = !self.is_text_page() && index < self.matches.len() && self.selected != index;
        if changed {
            self.selected = index;
        }
        changed
    }

    /// A text page has nothing to pick: its selection is the first visible line.
    pub fn is_text_page(&self) -> bool {
        matches!(self.kind, MenuKind::Info(_))
    }

    /// The first filtered row in view when `rows` fit, showing the selection.
    pub fn viewport(&mut self, rows: usize) -> usize {
        let len = self.matches.len();
        let page = self.is_text_page();
        if page {
            self.view.top = self.selected;
        }
        let top = self.view.fit(rows, len, (!page).then_some(self.selected));
        if page {
            self.selected = top;
        }
        top
    }

    pub fn layout(&self) -> MenuLayout<'_> {
        match self.kind {
            MenuKind::Confirm(_) => MenuLayout::Compact,
            _ => MenuLayout::Filtered(&self.filter),
        }
    }

    pub fn filtered(&self) -> Vec<ItemRef<'_>> {
        self.matches
            .iter()
            .map(|&i| self.kind.row(i).unwrap())
            .collect()
    }

    fn refilter(&mut self) {
        self.selected = 0;
        self.matches.clear();
        let query = self.layout().query().to_lowercase();
        let MenuKind::Commands(commands) = &self.kind else {
            let matches = self.kind.rows().filter(|row| row.search.contains(&query));
            self.matches.extend(matches.map(|row| row.index));
            return;
        };
        let query = query.trim_start_matches('/');
        let typed = query
            .parse::<Command>()
            .ok()
            .and_then(|command| command.spec().id);
        let query = typed.unwrap_or(query);
        for (i, item) in commands.iter().enumerate() {
            let id = item.value.spec().id;
            // A typed command id selects that command ahead of label matches.
            if id == Some(query) {
                self.matches.insert(0, i);
            } else if id.is_some_and(|id| id.contains(query)) || item.search.contains(query) {
                self.matches.push(i);
            }
        }
    }
    /// Edit the filter, which selects its first match. Compact menus have none.
    pub(crate) fn filter<R>(&mut self, edit: impl FnOnce(&mut Editor) -> R) {
        if matches!(self.layout(), MenuLayout::Filtered(_)) {
            edit(&mut self.filter);
            self.refilter();
        }
    }
    pub(super) fn selected_index(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }
}

impl App {
    /// Rows name their agent; the menu draws its live status and statistics.
    /// The status is also searchable, so the rows follow every change to it.
    pub(super) fn agent_items(&self) -> Vec<Item<AgentId>> {
        let agents = self.projection.agents.iter();
        let items = agents.map(|agent| {
            let suffix = self.projection.target_suffix(&agent.id);
            let label = format!("{}{suffix}", agent.name);
            Item::new(agent.id.clone(), label, self.agent_status(agent).label())
        });
        items.collect()
    }
    /// Rebuild an open menu that lists live state, keeping its selection: what reads
    /// its rows, drawing and input, calls this first, so none acts on stale ones.
    pub(crate) fn refresh_menu(&mut self) {
        let kind = match self.menu.as_ref().map(|menu| &menu.kind) {
            Some(MenuKind::Agents(_)) => MenuKind::Agents(self.agent_items()),
            Some(MenuKind::Attachments(_)) => MenuKind::Attachments(self.attachment_items()),
            Some(MenuKind::Queue(_)) => MenuKind::Queue(self.queue_items()),
            _ => return,
        };
        self.menu.as_mut().unwrap().replace_items(kind);
    }
    pub(super) fn open(&mut self, title: &str, kind: MenuKind) {
        self.next_menu_id.0 = self.next_menu_id.0.wrapping_add(1);
        self.menu = Some(Menu::new(self.next_menu_id, title.into(), kind));
    }
    pub(super) fn menu_loaded(&mut self, loaded: MenuLoaded) -> bool {
        let Some(menu) = self.menu.as_mut() else {
            return false;
        };
        let (id, result) = match (loaded, &menu.kind) {
            (MenuLoaded::Sessions(id, result), MenuKind::Sessions(_)) => {
                (id, result.map(MenuKind::Sessions))
            }
            (MenuLoaded::Files(id, items), MenuKind::Files(_, draft, at)) => {
                (id, Ok(MenuKind::Files(items, draft.clone(), *at)))
            }
            _ => return false,
        };
        if id != menu.id {
            return false;
        }
        match result {
            Ok(kind) => menu.replace_items(kind),
            Err(error) => self.toast(error),
        }
        true
    }

    pub(super) fn info(&mut self, title: &str, text: String) {
        self.open(
            title,
            MenuKind::Info(text.lines().map(|line| Item::new((), line, "")).collect()),
        );
    }
    pub(super) fn confirm(&mut self, action: ConfirmAction) {
        let question = action.question(self.title.as_ref(), &self.catalog().profile);
        let consequence = action.consequence();
        let items = vec![
            Item::new(ConfirmChoice::Yes(action), "Yes", consequence),
            Item::new(ConfirmChoice::No, "No", ""),
        ];
        self.open(&question, MenuKind::Confirm(items));
        // A stray Enter keeps working.
        self.menu.as_mut().expect("opened").select(1);
    }
    pub(super) fn menu_key(&mut self, mut key: KeyEvent) {
        if key.modifiers.contains(M::CONTROL) {
            if key.code == KeyCode::Char('p') {
                key.code = KeyCode::Up;
            }
            if key.code == KeyCode::Char('n') {
                key.code = KeyCode::Down;
            }
        }
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        let len = menu.matches.len();
        let last = len.saturating_sub(1);
        let selected = match key.code {
            KeyCode::Home => Some(0),
            KeyCode::End => Some(last),
            KeyCode::Up => Some(menu.selected.saturating_sub(1)),
            KeyCode::Down => Some((menu.selected + 1).min(last)),
            KeyCode::PageUp | KeyCode::PageDown => {
                let step = menu.view.page(key.code == KeyCode::PageDown, len);
                Some(menu.selected.saturating_add_signed(step).min(last))
            }
            _ => None,
        };
        if let Some(selected) = selected {
            menu.select(selected);
            return;
        }
        match key.code {
            KeyCode::Esc => self.menu = None,
            KeyCode::Enter | KeyCode::Tab => self.choose(),
            KeyCode::Delete => self.delete_draft_item(),
            _ => menu.filter(|input| input.handle(key)),
        }
    }
    pub(super) fn choose(&mut self) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let index = menu.selected_index();
        match (menu.kind, index) {
            (kind @ MenuKind::Info(_), _) => self.menu = Some(Menu { kind, ..menu }),
            (_, None) => {}
            (MenuKind::Commands(items), Some(index)) => self.command(items[index].value),
            (MenuKind::Models(items), Some(index)) => self.choose_model(items[index].value.clone()),
            (MenuKind::Modes(items), Some(index)) => {
                self.select_mode(&items[index].value);
            }
            (MenuKind::Approvals(items), Some(index)) => {
                self.choose_approvals(items[index].value);
            }
            (MenuKind::Agents(items), Some(index)) => {
                self.open_agent(items[index].value.clone());
            }
            (MenuKind::Sessions(items), Some(index)) => match items[index].value {
                SessionRef::Live(key) => self.host = Some(HostRequest::Activate(key)),
                // A lock may have been let go since the list was read: the host,
                // which knows its own closing sessions, decides.
                SessionRef::Saved(id, _) => self.host = Some(HostRequest::Open(id)),
            },
            (MenuKind::Files(items, draft, at), Some(index)) => {
                self.attach_file(&items[index].value, draft, at)
            }
            (MenuKind::Attachments(items), Some(index)) => {
                self.inspect_draft_item(items[index].value)
            }
            (MenuKind::Queue(items), Some(index)) => self.edit_queued(items[index].value),
            (MenuKind::Confirm(items), Some(index)) => match items[index].value.clone() {
                ConfirmChoice::No => {}
                ConfirmChoice::Yes(ConfirmAction::Exit) => self.host = Some(HostRequest::Quit),
                ConfirmChoice::Yes(ConfirmAction::CloseSession) => self.shutdown(),
                ConfirmChoice::Yes(ConfirmAction::CancelJob(id)) => {
                    self.call(CancelJob { job: id }, move |cancelled| {
                        Some(Work::Toast(match cancelled {
                            Ok(state) => format!("Job {id}: {}", state.word()),
                            Err(e) => e.to_string(),
                        }))
                    });
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::tests::models;
    use crate::tui::app::{Hit, SlotKey, Work};
    use crossterm::event::MouseEventKind;
    use ratatui::layout::Rect;

    fn menu_completion(menu: &Menu, error: Option<&str>) -> Work {
        fn result<T>(value: T, error: Option<&str>) -> Result<Vec<Item<T>>, String> {
            match error {
                Some(error) => Err(error.into()),
                None => Ok(vec![Item::new(value, "current", "loaded detail")]),
            }
        }
        Work::MenuLoaded(match &menu.kind {
            MenuKind::Sessions(_) => {
                MenuLoaded::Sessions(menu.id, result(SessionRef::Live(SlotKey::default()), error))
            }
            MenuKind::Files(..) => MenuLoaded::Files(
                menu.id,
                vec![Item::new(PathBuf::from("current"), "current", "")],
            ),
            _ => panic!("not an asynchronous menu"),
        })
    }

    #[tokio::test]
    async fn menu_loads_only_fill_the_originating_open_menu() {
        let (_root, mut app) = draft_fixture().await;
        for (kind, fallible) in [
            (MenuKind::Sessions(vec![]), true),
            (
                MenuKind::Files(vec![], app.reads.ticket.clone(), None),
                false,
            ),
        ] {
            app.open("Loading", kind.clone());
            let complete = |app: &App, error| menu_completion(app.menu.as_ref().unwrap(), error);
            let closed_success = complete(&app, None);
            let closed_failure = complete(&app, Some("obsolete failure"));
            let stale_success = complete(&app, None);
            key(&mut app, KeyCode::Esc, M::NONE);
            app.work(closed_success);
            assert!(app.menu.is_none());

            app.open("Newer request", kind);
            app.menu
                .as_mut()
                .unwrap()
                .filter(|input| input.insert("query"));
            app.work(closed_failure);
            app.work(stale_success);
            assert!(app.menu.as_ref().unwrap().kind.items().is_empty());
            assert!(app.toast.is_none());
            // A current failure keeps the menu and reports a toast.
            if fallible {
                app.work(complete(&app, Some("current failure")));
                assert_eq!(app.menu.as_ref().unwrap().title, "Newer request");
                assert!(app.menu.as_ref().unwrap().kind.items().is_empty());
                let toast = app.toast.take().map(|(toast, _)| toast);
                assert_eq!(toast.as_deref(), Some("current failure"));
            }
            let (current, replaced) = (complete(&app, None), complete(&app, None));
            app.work(current);
            let menu = app.menu.as_ref().unwrap();
            assert_eq!(menu.kind.items()[0].label, "current");
            assert_eq!(menu.layout().query(), "query");

            app.info("Replacement overlay", "Keep me".into());
            app.work(replaced);
            assert_eq!(app.menu.as_ref().unwrap().title, "Replacement overlay");
        }
    }

    /// The model picker lists the delegations, each marked with the model it starts on,
    /// then the models, selecting what the next message runs on; choosing a row chooses
    /// what it names.
    #[tokio::test]
    async fn the_model_picker_lists_delegations_then_models() {
        let (_root, mut app) = draft_fixture().await;
        let delegations = "delegations:\n  deep:\n    model: test/second\n    children: \
                           {test/first: Quick}\n  wide:\n    model: test/first\n    children: {}\n";
        app.reconfigure(&format!("{delegations}{}", models(&["second"])))
            .await;
        app.choice = Some(ModelChoice::Delegation("wide".parse().unwrap()));
        app.command(Command::Model);
        let menu = app.menu.as_ref().unwrap();
        let rows = menu.kind.items();
        let rows = Vec::from_iter(rows.iter().map(|row| (row.label, row.detail)));
        assert_eq!(
            rows,
            [
                ("deep", "delegation · test/second"),
                ("wide", "delegation · test/first"),
                ("test/first", "fixture"),
                ("test/second", "fixture"),
            ]
        );
        assert_eq!(menu.selected(), 1);
        let submitted = skyhook_display::Selection {
            choice: ModelChoice::Model("test/first".parse().unwrap()),
            mode: app.mode.clone(),
        };
        app.prefs.saved.send_modify(|prefs| {
            prefs.last = Some(submitted.clone());
            prefs.recent = vec![submitted.choice.clone()];
        });
        key(&mut app, KeyCode::Up, M::NONE);
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(
            app.choice,
            Some(ModelChoice::Delegation("deep".parse().unwrap()))
        );
        app.command(Command::Model);
        key(&mut app, KeyCode::End, M::NONE);
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(app.choice.as_ref().unwrap().to_string(), "test/second");
        // A fresh draft uses what was submitted, not the last picker row visited.
        let mut sibling = app.sibling(None, app.sessions.clone(), app.tx.clone());
        assert_eq!(sibling.choice, Some(submitted.choice));
        sibling.command(Command::Model);
        let menu = sibling.menu.as_ref().unwrap();
        assert_eq!(menu.kind.items()[0].label, "test/first");
        assert_eq!(menu.selected(), 0);
    }

    #[tokio::test]
    async fn palette_hover_owns_selection_without_background_or_stationary_updates() {
        let (_root, mut app) = fixture().await;
        // The palette's selected value must belong to the admitted catalog.
        app.reconfigure(&models(&["second", "third"])).await;
        let models = |labels: [(&str, &str); 3]| {
            let items = labels.map(|(value, label)| {
                Item::new(ModelChoice::Model(value.parse().unwrap()), label, "")
            });
            MenuKind::Models(items.into())
        };
        let row = |app: &mut App, index| {
            draw(app);
            let mut hits = app.render.hits.iter();
            hits.find_map(|(rect, hit)| matches!(hit, Hit::Menu(i) if *i == index).then_some(*rect))
                .unwrap()
        };
        app.open(
            "Models",
            models([
                ("test/first", "First"),
                ("test/second", "Second"),
                ("test/third", "Third"),
            ]),
        );
        let second = row(&mut app, 1);
        let selected = |app: &App| app.menu.as_ref().unwrap().selected();
        mouse(&mut app, second, MouseEventKind::Moved);
        assert_eq!(selected(&app), 1);
        key(&mut app, KeyCode::Down, M::NONE);
        assert_eq!(selected(&app), 2);
        mouse(&mut app, second, MouseEventKind::Moved);
        assert_eq!(selected(&app), 2);
        // A physical move inside the same row can take over from the keyboard.
        let moved = Rect {
            x: second.x + 1,
            ..second
        };
        mouse(&mut app, moved, MouseEventKind::Moved);
        assert_eq!(selected(&app), 1);
        let selected_agent = app.selected.clone();
        let tree_rect = app.render.tree_rect;
        mouse(&mut app, tree_rect, MouseEventKind::Moved);
        assert_eq!(selected(&app), 1);
        assert_eq!(app.selected, selected_agent);
        key(&mut app, KeyCode::Enter, M::NONE);
        assert!(app.menu.is_none());
        assert_eq!(app.choice.as_ref().unwrap().to_string(), "test/second");
        let filtered = [
            ("test/hidden", "Hidden"),
            ("test/first", "Visible first"),
            ("test/second", "Visible second"),
        ];
        app.open("Models", models(filtered));
        app.menu
            .as_mut()
            .unwrap()
            .filter(|input| input.set("Visible".into()));
        let visible_second = row(&mut app, 1);
        mouse(&mut app, visible_second, MouseEventKind::Moved);
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(app.choice.as_ref().unwrap().to_string(), "test/second");
    }

    /// The pointer picks among the rows shown without moving them, in a palette
    /// and on a text page, which it never selects beneath; the keyboard still
    /// scrolls to what it selects.
    #[tokio::test]
    async fn pointer_keeps_a_scrolled_menu_in_place_while_keys_reveal() {
        use crossterm::event::MouseButton;
        let (_root, mut app) = fixture().await;
        for index in 0..40 {
            app.local_notice(format!("Message number {index} beneath the menu"));
        }
        let rows = |app: &mut App| -> Vec<(usize, Rect)> {
            draw(app);
            let hits = app.render.hits.iter();
            let rows = hits.filter_map(|(rect, hit)| match hit {
                Hit::Menu(index) => Some((*index, *rect)),
                _ => None,
            });
            rows.collect()
        };
        let top = |app: &mut App| rows(app)[0].0;
        let left = MouseButton::Left;
        let drag = |app: &mut App, rows: &[(usize, Rect)]| {
            for (index, kind) in [
                (1, MouseEventKind::Moved),
                (3, MouseEventKind::Down(left)),
                (6, MouseEventKind::Drag(left)),
                (6, MouseEventKind::Up(left)),
            ] {
                mouse(app, rows[index].1, kind);
            }
        };

        let models = (0..30).map(|index| {
            let name = format!("test/model-{index}");
            Item::new(ModelChoice::Model(name.parse().unwrap()), name, "")
        });
        app.open("Models", MenuKind::Models(models.collect()));
        key(&mut app, KeyCode::End, M::NONE);
        let shown = rows(&mut app);
        let first = shown[0].0;
        assert!(first > 0 && shown.last().unwrap().0 == 29);
        for row in [1, 4] {
            mouse(&mut app, shown[row].1, MouseEventKind::Moved);
            mouse(&mut app, shown[row].1, MouseEventKind::Drag(left));
            assert_eq!(top(&mut app), first);
            assert_eq!(app.menu.as_ref().unwrap().selected(), first + row);
        }
        // Up moves within the rows shown, then scrolls one at a time.
        for _ in 0..5 {
            key(&mut app, KeyCode::Up, M::NONE);
        }
        assert_eq!(top(&mut app), first - 1);
        key(&mut app, KeyCode::Home, M::NONE);
        assert_eq!(top(&mut app), 0);
        // A page moves the view and the selection by the rows shown, so the
        // selection keeps its place on screen.
        let page = rows(&mut app).len();
        let selected = |app: &App| app.menu.as_ref().unwrap().selected();
        press(&mut app, &[KeyCode::Down, KeyCode::Down, KeyCode::PageDown]);
        assert_eq!((top(&mut app), selected(&app)), (page, page + 2));
        key(&mut app, KeyCode::PageUp, M::NONE);
        assert_eq!((top(&mut app), selected(&app)), (0, 2));
        key(&mut app, KeyCode::End, M::NONE);
        assert_eq!(top(&mut app), first);
        // Clicking a row still chooses it.
        let shown = rows(&mut app);
        click(&mut app, shown[2].1);
        assert!(app.menu.is_none());
        assert_eq!(
            app.choice.as_ref().unwrap().to_string(),
            format!("test/model-{}", first + 2)
        );

        let lines: Vec<_> = (0..60).map(|line| format!("line {line}")).collect();
        app.info("Page", lines.join("\n"));
        let page = rows(&mut app).len();
        key(&mut app, KeyCode::PageDown, M::NONE);
        let shown = rows(&mut app);
        assert_eq!(shown[0].0, page);
        drag(&mut app, &shown);
        assert_eq!(top(&mut app), page);
        assert!(app.menu.as_ref().is_some_and(Menu::is_text_page));
        assert!(app.selection.is_none() && app.clipboard.is_none());
        key(&mut app, KeyCode::Down, M::NONE);
        assert_eq!(top(&mut app), page + 1);
        // At the end of the page, Up scrolls back at once.
        key(&mut app, KeyCode::End, M::NONE);
        let last = top(&mut app);
        assert_eq!(last + shown.len(), lines.len());
        key(&mut app, KeyCode::Up, M::NONE);
        assert_eq!(top(&mut app), last - 1);
    }

    /// A confirmation asks its whole question right above Yes and No, without
    /// a filter, and starts on No: neither a stray Enter nor a typed or pasted
    /// key confirms.
    #[tokio::test]
    async fn a_confirmation_asks_its_question_and_starts_on_no() {
        let (_root, mut app) = fixture().await;
        app.confirm(ConfirmAction::Exit);
        let screen = draw(&mut app);
        let lines: Vec<_> = screen.lines().collect();
        let mut hits = app.render.hits.iter();
        let yes = hits.find_map(|(rect, hit)| matches!(hit, Hit::Menu(0)).then_some(rect.y));
        let yes = usize::from(yes.unwrap());
        assert!(lines[yes - 1].contains("Quit Skyhook?"));
        assert!(lines[yes].contains("Yes   stops running work in this terminal's"));
        assert!(lines[yes + 2].contains("Enter choose"));
        // Below four rows the help line gives way first: the title's first line
        // still names the action above the choices, the selected one at least.
        app.menu = None;
        app.title = Some(SessionTitle {
            text: "a long automatic title from the first prompt".into(),
            source: skyhook_display::session::TitleSource::Prompt,
        });
        app.confirm(ConfirmAction::CloseSession);
        // A notice takes a row above the menu.
        app.toast("notice");
        for (height, first) in [(10, 0), (9, 1)] {
            let screen = draw_sized(&mut app, 40, height);
            let lines: Vec<_> = screen.lines().collect();
            let rows: Vec<_> = (app.render.hits.iter())
                .filter_map(|(rect, hit)| matches!(hit, Hit::Menu(_)).then_some(rect.y))
                .collect();
            assert_eq!(rows.len(), 2 - first, "{screen}");
            let top = usize::from(rows[0]);
            assert!(lines[top - 1].contains("Close session a long"), "{screen}");
            assert!(lines[top].contains(["Yes", "No"][first]), "{screen}");
        }
        app.confirm(ConfirmAction::Exit);
        app.event(crossterm::event::Event::Paste(" ".into()));
        press(&mut app, &[KeyCode::Enter]);
        assert!(app.menu.is_none() && app.host.is_none());
        app.confirm(ConfirmAction::Exit);
        press(&mut app, &[KeyCode::Up, KeyCode::Enter]);
        assert!(matches!(app.host, Some(HostRequest::Quit)));
    }

    /// A shorter viewport scrolls to keep the selection in view, so Enter never
    /// chooses a row that is not shown.
    #[tokio::test]
    async fn a_shrinking_palette_keeps_its_selection_in_view() {
        let (_root, mut app) = fixture().await;
        let models = (0..30).map(|index| {
            let name = format!("test/model-{index}");
            Item::new(ModelChoice::Model(name.parse().unwrap()), name, "")
        });
        app.open("Models", MenuKind::Models(models.collect()));
        key(&mut app, KeyCode::End, M::NONE);
        let shown = |app: &mut App, height| {
            draw_sized_buffer(app, 80, height);
            let hits = app.render.hits.iter();
            let rows = hits.filter_map(|(_, hit)| match hit {
                Hit::Menu(index) => Some(*index),
                _ => None,
            });
            rows.collect::<Vec<_>>()
        };
        let tall = shown(&mut app, 32);
        let short = shown(&mut app, 22);
        assert!(short.len() < tall.len());
        assert_eq!(app.menu.as_ref().unwrap().selected(), 29);
        assert_eq!(short.last(), Some(&29));
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(app.choice.as_ref().unwrap().to_string(), "test/model-29");
    }
}
