//! Column beside the transcript: the product's name, the session's title, which
//! opens a rename when clicked, the viewed agent's capabilities and todos, and the
//! MCP servers it can use. A section with nothing to list is left out.

use super::painting::{fill, r, text};
use crate::tui::app::{App, Hit};
use crate::tui::format;
use crate::tui::theme::theme;
use crate::tui::wrapping::{clipped, wrap_words};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{
    Catalog,
    mcp::{McpDefault, McpServerStatus},
    session::TodoStatus,
};
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

/// The narrowest terminal that leaves room for a side column.
pub(super) const SIDEBAR_MIN_TERMINAL: u16 = 100;

/// A side column takes a quarter of a wide terminal, within readable bounds.
pub(super) fn sidebar_width(width: u16) -> u16 {
    (width / 4).clamp(32, 48)
}

enum SidebarLine {
    Title(String),
    /// Text, its colour, and the colour of a leading status marker.
    Item(String, Color, Option<Color>),
    Blank,
}

pub(super) fn draw_sidebar(frame: &mut Frame, app: &mut App, rect: Rect) {
    app.read_grants();
    let catalog = app.catalog();
    let sidebar = Sidebar::of(app, &catalog);
    let mut lines = Vec::new();
    for McpRow {
        name,
        status,
        availability,
    } in sidebar.servers()
    {
        if lines.is_empty() {
            lines.push(SidebarLine::Title("MCP servers".into()));
            lines.push(SidebarLine::Blank);
        }
        let (mark, detail, color) = match status {
            Some(McpServerStatus::Connected { tools }) => {
                ("●", format!("{tools} tools"), theme().ui.emphasis)
            }
            Some(McpServerStatus::Failed(error)) => {
                ("✗", format!("failed: {error}"), theme().ui.warning)
            }
            Some(McpServerStatus::Skipped) => ("○", "skipped".into(), theme().ui.muted),
            Some(McpServerStatus::Unstarted) | None => {
                ("○", "not started".into(), theme().ui.muted)
            }
        };
        let (mark, color, text) = match availability {
            Availability::Available => (mark, color, theme().ui.fg),
            Availability::Added => ("+", theme().ui.success, theme().ui.fg),
            Availability::Removed => (mark, theme().ui.muted, theme().ui.muted),
        };
        lines.push(SidebarLine::Item(
            format!("{mark} {name}"),
            text,
            Some(color),
        ));
        lines.push(SidebarLine::Item(
            format!("  {detail}"),
            theme().ui.muted,
            None,
        ));
    }

    let todos = (app.projection.outline(&app.selected)).map(|outline| &outline.todos);
    let todos = todos.map(Vec::as_slice).unwrap_or_default();
    if !todos.is_empty() {
        if !lines.is_empty() {
            lines.push(SidebarLine::Blank);
        }
        let done = todos
            .iter()
            .filter(|item| item.status == TodoStatus::Completed)
            .count();
        lines.push(SidebarLine::Title(format!("Todos {done}/{}", todos.len())));
        lines.push(SidebarLine::Blank);
    }
    for item in todos {
        // The agent tree's status vocabulary.
        let (mark, mark_color, color) = match item.status {
            TodoStatus::Pending => ("·", theme().ui.muted, theme().ui.muted),
            TodoStatus::InProgress => ("●", theme().ui.emphasis, theme().ui.fg),
            TodoStatus::Completed => ("✓", theme().ui.success, theme().ui.muted),
        };
        let text = format!("{mark} {}", item.text);
        lines.push(SidebarLine::Item(text, color, Some(mark_color)));
    }

    // Host capabilities take this product's titles; undeclared ones keep their names.
    let declared = &catalog.profile.capabilities;
    let mut pinned = Vec::new();
    if let Some(capabilities) = sidebar.shown().filter(|set| !set.is_empty()) {
        pinned.push(SidebarLine::Title("Capabilities".into()));
        pinned.push(SidebarLine::Blank);
        for capability in capabilities.iter() {
            let label = capability.title(declared);
            let line = clipped(
                Line::from(format!("· {label}")),
                rect.width.saturating_sub(5) as usize,
            );
            pinned.push(SidebarLine::Item(
                line.to_string(),
                theme().ui.fg,
                Some(theme().ui.muted),
            ));
        }
    }

    fill(frame, rect, theme().ui.panel);
    // The product's name heads the column, then one row of padding above and below
    // what the session shows.
    let name = &catalog.profile.display_name;
    let name_width = (name.width() as u16).min(rect.width.saturating_sub(2));
    text(
        frame,
        r(
            rect.x + (rect.width - name_width) / 2,
            rect.y,
            name_width,
            1,
        ),
        clipped(
            Line::styled(name.clone(), Style::default().add_modifier(Modifier::BOLD)),
            name_width as usize,
        ),
        theme().ui.strong,
        theme().ui.panel,
    );
    let rect = r(
        rect.x,
        rect.y + 2,
        rect.width,
        rect.height.saturating_sub(3),
    );
    // The title stands alone on the first row, above a blank one.
    let rect = match app.title.as_ref().filter(|_| rect.height > 0) {
        Some(title) => {
            let row = r(rect.x + 1, rect.y, rect.width.saturating_sub(3), 1);
            let title = format::clean(&title.text).replace('\n', " ");
            let title = Line::styled(title, Style::default().add_modifier(Modifier::BOLD));
            let title = clipped(title, row.width as usize);
            text(frame, row, title, theme().ui.emphasis, theme().ui.panel);
            app.render.hits.push((row, Hit::SessionTitle));
            r(
                rect.x,
                rect.y + 2,
                rect.width,
                rect.height.saturating_sub(2),
            )
        }
        None => rect,
    };
    // Capabilities keep the bottom rows; the rest scrolls off above a blank row.
    let pinned = wrapped(pinned, rect.width);
    let pinned_height = (pinned.len() as u16).min(rect.height);
    let bottom = r(
        rect.x,
        rect.bottom() - pinned_height,
        rect.width,
        pinned_height,
    );
    draw_rows(frame, bottom, &pinned);
    let above = rect
        .height
        .saturating_sub(pinned_height + u16::from(pinned_height > 0));
    draw_rows(
        frame,
        r(rect.x, rect.y, rect.width, above),
        &wrapped(lines, rect.width),
    );
}

/// A draft uses the chosen mode's root grants and default servers; an open
/// session keeps its own servers and can show what a pending mode would change.
struct Sidebar<'a> {
    catalog: &'a Catalog,
    statuses: Option<&'a BTreeMap<String, McpServerStatus>>,
    running: Option<&'a CapabilitySet>,
    pending: Option<&'a CapabilitySet>,
}

impl<'a> Sidebar<'a> {
    fn of(app: &'a App, catalog: &'a Catalog) -> Self {
        static NONE: CapabilitySet = CapabilitySet::empty();
        if app.viewer().is_none() {
            let mode = catalog.modes.get(&app.mode);
            return Self {
                catalog,
                statuses: None,
                running: None,
                pending: Some(mode.map_or(&NONE, |mode| &mode.root_grants)),
            };
        }
        let (running, pending) = match app.grants() {
            Some(grants) => (grants.running.as_ref(), grants.sent.get(&app.mode)),
            // Until the session answers: what the journal recorded, which can
            // overstate a reopened session's agents.
            None => {
                let outline = app.projection.outline(&app.selected);
                (outline.map(|outline| &outline.capabilities), None)
            }
        };
        Self {
            catalog,
            statuses: Some(&app.snapshot.mcp),
            running,
            pending,
        }
    }

    fn shown(&self) -> Option<&CapabilitySet> {
        self.pending.or(self.running)
    }

    fn servers(&self) -> impl Iterator<Item = McpRow<'_>> {
        self.catalog.mcp.iter().filter_map(move |(name, server)| {
            let status = match self.statuses {
                Some(statuses) => Some(statuses.get(name)?),
                None if server.default == McpDefault::On => None,
                None => return None,
            };
            let permits = |granted: Option<&CapabilitySet>| {
                granted.map(|granted| {
                    server
                        .requires
                        .iter()
                        .all(|needed| granted.contains(needed))
                })
            };
            let availability = match (permits(self.running), permits(self.pending)) {
                (Some(false), Some(true)) => Availability::Added,
                (Some(true), Some(false)) => Availability::Removed,
                (_, Some(true)) | (Some(true), None) => Availability::Available,
                _ => return None,
            };
            Some(McpRow {
                name,
                status,
                availability,
            })
        })
    }
}

/// How a pending mode choice would change a server's availability to the
/// running agent. Without both, a listed server is simply available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Availability {
    Available,
    Added,
    Removed,
}

struct McpRow<'a> {
    name: &'a str,
    /// Known once a session has started its servers.
    status: Option<&'a McpServerStatus>,
    availability: Availability,
}

/// Continuation rows hang under the text, past the two-cell marker. Returns
/// each visual row with its indent.
fn wrapped(lines: impl IntoIterator<Item = SidebarLine>, width: u16) -> Vec<(u16, SidebarLine)> {
    let width = width.saturating_sub(5) as usize;
    let mut rows = Vec::new();
    for line in lines {
        let text = match &line {
            SidebarLine::Title(text) | SidebarLine::Item(text, ..) => text.as_str(),
            SidebarLine::Blank => "",
        };
        // Byte length bounds the number of cells, even for a multi-byte marker.
        if text.len() <= width && !text.contains(char::is_control) {
            rows.push((0, line));
            continue;
        }
        let wrapped = wrap_words(Line::from(format::clean(text).replace('\n', " ")), width);
        for (index, row) in wrapped.into_iter().enumerate() {
            let row = row.to_string();
            let row = match &line {
                SidebarLine::Title(_) => SidebarLine::Title(row),
                SidebarLine::Item(_, color, mark) => {
                    SidebarLine::Item(row, *color, mark.filter(|_| index == 0))
                }
                SidebarLine::Blank => SidebarLine::Blank,
            };
            rows.push((u16::from(index > 0) * 2, row));
        }
    }
    rows
}

/// The rows that fit in `capacity`, and how many items the rest hold when they do
/// not all fit. A row of its own then counts the rest, and an item that would only
/// partly fit above it is counted rather than cut.
fn overflow(rows: &[(u16, SidebarLine)], capacity: usize) -> (usize, Option<usize>) {
    if rows.len() <= capacity {
        return (rows.len(), None);
    }
    let starts = |(indent, _): &&(u16, SidebarLine)| *indent == 0;
    let mut shown = capacity.saturating_sub(1);
    while shown > 0 && rows[shown].0 > 0 {
        shown -= 1;
    }
    let items = rows[shown..].iter().filter(starts);
    let hidden = items.filter(|(_, row)| matches!(row, SidebarLine::Item(..)));
    (shown, Some(hidden.count()))
}

fn draw_rows(frame: &mut Frame, rect: Rect, rows: &[(u16, SidebarLine)]) {
    let width = rect.width.saturating_sub(3);
    let (shown, hidden) = overflow(rows, rect.height as usize);
    if let Some(hidden) = hidden.filter(|_| rect.height > 0) {
        text(
            frame,
            r(rect.x + 2, rect.y + shown as u16, width, 1),
            format!("+{hidden} more"),
            theme().ui.muted,
            theme().ui.panel,
        );
    }
    for (y, (indent, row)) in rows[..shown].iter().enumerate() {
        let y = rect.y + y as u16;
        match row {
            // A title is bold and stands one column left of what it lists.
            SidebarLine::Title(title) => {
                let title = Span::styled(
                    title.as_str(),
                    Style::default().add_modifier(Modifier::BOLD),
                );
                text(
                    frame,
                    r(rect.x + 1, y, width, 1),
                    title,
                    theme().ui.fg,
                    theme().ui.panel,
                );
            }
            SidebarLine::Item(item, color, mark) => {
                let rect = r(rect.x + 2 + indent, y, width.saturating_sub(*indent), 1);
                text(frame, rect, item.as_str(), *color, theme().ui.panel);
                if let Some(mark) = mark {
                    frame.buffer_mut()[(rect.x, y)].set_fg(*mark);
                }
            }
            SidebarLine::Blank => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use skyhook_display::tool::policy::Capability;

    #[test]
    fn capability_labels_fit_one_row_of_the_narrowest_sidebar() {
        // The sidebar is never narrower than 32 columns.
        for capability in Capability::ALL {
            let text = format!("· {}", capability.title(&[]));
            let line = SidebarLine::Item(text, Color::Reset, None);
            assert_eq!(wrapped([line], 32).len(), 1, "{capability}");
        }
    }

    #[test]
    fn overflow_counts_hidden_items_and_never_cuts_one() {
        let item = |text: &str| SidebarLine::Item(text.into(), Color::Reset, None);
        let lines = [
            SidebarLine::Title("Todos".into()),
            SidebarLine::Blank,
            item("short"),
            item(&"wrapping ".repeat(8)),
            item("last"),
        ];
        let rows = wrapped(lines, 32);
        assert_eq!(overflow(&rows, rows.len()), (rows.len(), None));
        // The wrapping item would only partly fit above the count's row.
        assert_eq!(overflow(&rows, 5), (3, Some(2)));
        assert_eq!(overflow(&rows, 1), (0, Some(3)));
    }

    #[tokio::test]
    async fn a_draft_titles_the_host_capabilities_its_product_declares() {
        use crate::tests::{CONFIG, Fixture};
        use crate::tui::app::tests::{draft_fixture, draw_sized};
        let (_root, mut app) = draft_fixture().await;
        app.prefs.saved.send_modify(|prefs| prefs.sidebar = true);
        let mut product = Fixture::default();
        product.profile.capabilities =
            vec![skyhook_display::tool::policy::HostCapabilityDeclaration {
                name: "example.review".parse().unwrap(),
                title: "Review findings".into(),
            }];
        let yaml =
            format!("{CONFIG}modes:\n  general:\n    capabilities: [read, example.review]\n");
        app.relaunch(&product, &yaml).await;
        let screen = draw_sized(&mut app, 120, 30);
        assert!(screen.contains("· Review findings"), "{screen}");
    }

    #[tokio::test]
    async fn mcp_servers_follow_the_chosen_mode_and_mark_pending_changes() {
        use crate::tests::CONFIG;
        use crate::tui::app::tests::{attach, draft_fixture, grants_read, shut_down, shutdown};
        use Availability::*;
        let (_root, mut app) = draft_fixture().await;
        let missing = app.workspace.join("missing-mcp-server");
        let missing = serde_json::to_string(&missing.to_string_lossy()).unwrap();
        let mode = |name: &str| Some(name.parse().unwrap());
        let configure =
            async |app: &mut App,
                   general: &str,
                   tools: &str,
                   root: Option<skyhook_display::config::mode::ModeName>| {
                let yaml = format!(
                    "{CONFIG}modes:\n  general:\n    capabilities: [{general}]\n  tools:\n    capabilities: [{tools}]\nmcp:\n  reader:\n    transport: stdio\n    start_command: [{missing}]\n    capabilities: [read]\n  writer:\n    transport: stdio\n    start_command: [{missing}]\n    capabilities: [write]\n"
                );
                app.relaunch(&skyhook::product::Skyhook, &yaml).await;
                app.mode = root.unwrap();
            };
        let listed = |app: &mut App, mode: &str| {
            app.mode = mode.parse().unwrap();
            let catalog = app.catalog();
            let sidebar = Sidebar::of(app, &catalog);
            let rows = sidebar.servers();
            let rows =
                rows.map(|row| (row.name.to_owned(), row.availability, row.status.is_some()));
            rows.collect::<Vec<_>>()
        };
        let reader = |availability, started| vec![("reader".to_owned(), availability, started)];
        configure(&mut app, "read", "read, mcp", mode("general")).await;
        // A draft lists what its chosen mode permits; no mode grants `writer`.
        assert!(listed(&mut app, "general").is_empty());
        assert_eq!(listed(&mut app, "tools"), reader(Available, false));
        // A running agent keeps its servers listed; a pending choice marks changes,
        // whichever mode is chosen once the session has said what each would grant.
        let cases = [
            ("general", vec![], "tools", reader(Added, true)),
            (
                "tools",
                reader(Available, true),
                "general",
                reader(Removed, true),
            ),
        ];
        for (running, kept, pending, changed) in cases {
            configure(&mut app, "read", "read, mcp", mode(running)).await;
            let viewer = app.create().await;
            attach(&mut app, viewer).await;
            grants_read(&mut app).await;
            assert_eq!(listed(&mut app, running), kept, "{running}");
            assert_eq!(listed(&mut app, pending), changed, "{running}");
            // The capabilities shown are those the pending mode would grant.
            let catalog = app.catalog();
            let grants = Sidebar::of(&app, &catalog);
            let shown = grants.shown().unwrap();
            assert_eq!(shown.contains(&Capability::Mcp), pending == "tools");
            shut_down(&app).await;
        }

        // A reopened session whose configuration redefined `tools` without mcp, while
        // `general` grants it instead. How the configuration narrows what a resumed
        // session may use is the library's.
        configure(&mut app, "read", "read, mcp", mode("tools")).await;
        let viewer = app.create().await;
        let id = viewer.facts().id;
        shutdown(&viewer).await;
        drop(viewer);
        configure(&mut app, "read, mcp", "read", mode("general")).await;
        let viewer = app.resume(id).await;
        attach(&mut app, viewer).await;
        grants_read(&mut app).await;
        // Still able to use mcp, the root would lose it on its next message in the
        // redefined `tools`, whose name it already runs under.
        let reopened = (listed(&mut app, "tools"), listed(&mut app, "general"));
        assert_eq!(reopened, (reader(Removed, true), reader(Available, true)));
        shut_down(&app).await;
    }

    #[tokio::test]
    async fn a_draft_lists_only_servers_its_roots_depth_allows() {
        use crate::tests::CONFIG;
        use crate::tui::app::tests::draft_fixture;
        let (_root, mut app) = draft_fixture().await;
        let yaml = "modes:\n  general:\n    capabilities: [read, mcp, agents]\nmcp:\n  reader:\n    transport: stdio\n    start_command: [server]\n    capabilities: [read]\n  delegator:\n    transport: stdio\n    start_command: [server]\n    capabilities: [agents]\n";
        // Without depth to give children, the root holds no `agents`.
        for (depth, expected) in [(0, &["reader"][..]), (1, &["delegator", "reader"])] {
            app.reconfigure(&format!("{CONFIG}{yaml}max_child_depth: {depth}\n"))
                .await;
            let catalog = app.catalog();
            let sidebar = Sidebar::of(&app, &catalog);
            let rows = sidebar.servers();
            let listed: Vec<_> = rows.map(|row| row.name).collect();
            assert_eq!(listed, expected, "{depth}");
        }
    }
}
