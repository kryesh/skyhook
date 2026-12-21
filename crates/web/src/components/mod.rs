//! The client's components, one per file with its stylesheet beside it: primitives, then
//! the components composed of them, each where something is reused or is a shared primitive
//! of the design. A screen composes these and may hold layout of its own; a component owns
//! its classes. The design canvas is the source of how each looks and behaves.

mod app_frame;
mod approval_card;
mod approvals_choice;
mod ask_card;
mod button;
mod card_frame;
mod card_header;
mod center_frame;
mod change_mark;
mod check;
mod code_block;
mod code_editor;
mod composer;
mod confirm;
mod connect_machine;
mod connected;
mod copy_button;
mod daemon_download;
mod data_table;
mod device_sign_in;
mod disclosure;
mod failure_card;
mod field;
mod field_note;
mod file_view;
mod host_table;
mod icon;
mod image;
mod input;
mod item_list;
mod kept;
mod key_value;
mod list_beside;
mod list_row;
mod load_more;
mod machine_health;
mod machine_workspaces;
mod main_header;
mod markdown;
mod message;
mod message_queue;
mod meter;
mod mode_picker;
mod model_picker;
mod new_session_summary;
mod notice;
mod option_card;
mod owner_choice;
mod page_header;
mod picker_button;
mod product_badge;
mod product_picker;
mod question_card;
mod rail;
mod reasoning;
mod scope_form;
mod screen;
mod secret_field;
mod section_label;
mod segmented;
mod select;
mod session_filters;
mod session_row;
mod session_section;
mod session_table;
mod setting_controls;
mod setting_folds;
mod setting_rows;
mod setting_table;
mod settings_entry_table;
mod settings_list;
mod settings_list_pane;
mod settings_list_row;
mod settings_pane;
mod settings_pane_header;
mod settings_scope_tabs;
mod settings_table_pane;
mod sheet;
mod sign_in_card;
mod spans;
mod sparkline;
mod split_pane;
mod stale_notice;
mod stat_tile;
mod state_glyph;
mod steps;
mod switch;
mod switcher;
mod tabs;
mod tag;
mod todo_list;
mod tool_calls;
mod tool_data;
mod transcript;
mod tree_edits;
mod tree_row;
mod wordmark;
mod workspace_picker;

pub use crate::hosts::HostLine;
pub use app_frame::{AppFrame, SidebarToggle};
pub use approval_card::{ApprovalCard, Approve, scope_words};
pub use approvals_choice::ApprovalsChoice;
pub use ask_card::AskCard;
pub use button::{Action, Button, Variant};
pub use card_frame::CardFrame;
pub use card_header::CardHeader;
pub use center_frame::CenterFrame;
pub use change_mark::{ChangeMark, Mark};
pub use check::{Check, CheckKind};
pub use code_block::{Code, CodeBlock, CodeLine, LineMark, coloured};
pub use code_editor::{Bar, CodeEditor};
pub use composer::{Composer, ComposerAttach, ComposerKind, Secondary, focus_message, object_url};
pub use confirm::Confirm;
pub use connect_machine::ConnectMachine;
pub use connected::Connected;
pub use copy_button::CopyButton;
pub use daemon_download::DaemonDownload;
pub use data_table::{
    Cell, Choose, Column, Content, DataTable, Detail, Frame, More, Row, Sorted, Width, by_key,
    by_place,
};
pub use device_sign_in::DeviceSignIn;
pub use disclosure::{Disclosure, DisclosureStyle};
pub use failure_card::FailureCard;
pub use field::{ChoiceField, Control, Field};
pub use field_note::FieldNote;
pub use file_view::{Drawn, FileView};
pub use host_table::{HostTable, glyph as host_glyph};
pub use icon::{Icon, IconName};
pub use image::Image;
pub use input::{Completes, Edge, Input};
pub use item_list::ItemList;
pub use kept::Kept;
pub use key_value::{KeyValue, Pair};
pub use list_beside::{ListBeside, ListLayout};
pub use list_row::{ListRow, RowControl};
pub use load_more::{LoadMore, MoreVariant, ScrollMore};
pub use machine_health::{MachineHealth, Samples};
pub use machine_workspaces::{MachineWorkspaces, Workspace};
pub use main_header::MainHeader;
pub use markdown::{FileLinks, FilePictures, Markdown, MarkdownPage, MarkdownSize};
pub use message::Message;
pub use message_queue::MessageQueue;
pub use meter::{Meter, MeterSize, Readout};
pub use mode_picker::ModePicker;
pub use model_picker::ModelPicker;
pub use new_session_summary::NewSessionSummary;
pub use notice::{Notice, NoticeTone};
pub use option_card::OptionCard;
pub use page_header::{Level, PageHeader};
use picker_button::PickerButton;
pub use product_badge::{Badge, ProductBadge};
pub use product_picker::ProductPicker;
pub use question_card::QuestionCard;
pub use reasoning::Reasoning;
pub use scope_form::scope_fields;
pub use screen::{Screen, narrow, observe_width};
pub use secret_field::SecretField;
pub use section_label::SectionLabel;
pub use segmented::{Segment, Segmented};
pub use select::{Opt, Select};
pub use session_filters::SessionFilters;
pub use todo_list::TodoList;
pub use tool_calls::{CallPages, MoreCalls, ToolCalls};
pub use tool_data::{ToolArguments, ToolSection, output_part};
pub use transcript::{Opened, Standing, Transcript};

pub use owner_choice::OwnerChoice;
pub use session_row::{Density, Meta, SessionRow, glyph as session_glyph};
pub use session_section::SessionSection;
pub use session_table::SessionTable;
pub use setting_folds::SettingFolds;
pub use setting_rows::{Notes, OnEdit, Placed, SettingField, SettingRows};
pub use setting_table::SettingTable;
pub use settings_entry_table::SettingsEntryTable;
pub use settings_list::{ListItem, Plus, SettingsList, Switched};
pub use settings_list_pane::SettingsListPane;
pub use settings_list_row::SettingsListRow;
pub use settings_pane::SettingsPane;
pub use settings_pane_header::{PaneTab, SettingsPaneHeader, TabNote};
pub use settings_scope_tabs::SettingsScopeTabs;
pub use settings_table_pane::SettingsTablePane;
pub use sheet::Sheet;
pub use sign_in_card::SignInCard;
pub use spans::{Elapsed, Span, Spans};
pub use sparkline::Sparkline;
pub use split_pane::{SPLIT_WIDTH, SplitPane};
pub use stale_notice::StaleNotice;
pub use stat_tile::StatTile;
pub use state_glyph::{Glyph, StateGlyph};
pub use steps::{Step, StepSecret, StepState, Steps};
pub use switch::Switch;
pub use switcher::{Shortcut, SwitchItem, Switcher, SwitcherHandle, install_shortcuts};
pub use tabs::{Tab, TabAside, TabVariant, Tabs};
pub use tag::Tag;
pub use tree_edits::{Naming, TreeEditState, TreeEdits};
pub use tree_row::TreeRow;
pub use wordmark::Wordmark;
pub use workspace_picker::WorkspacePath;

use leptos::prelude::{Callable as _, Callback};

/// A control's size step: its height, text, side padding and icon are the step's tokens,
/// which a narrow container turns into the touch step's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Size {
    Row,
    Toolbar,
    #[default]
    Form,
    Touch,
}

impl Size {
    pub fn name(self) -> &'static str {
        match self {
            Self::Row => "row",
            Self::Toolbar => "toolbar",
            Self::Form => "form",
            Self::Touch => "touch",
        }
    }
}

/// An ink: what holds it, or one of the role tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Current,
    Normal,
    Second,
    Muted,
    Accent,
    Info,
    Good,
    Warn,
    Caution,
    Bad,
}

impl Tone {
    /// The colour words of this tone are drawn in.
    pub fn ink(self) -> &'static str {
        match self {
            Self::Current => "inherit",
            Self::Normal => "var(--sk-ink)",
            Self::Second => "var(--sk-ink-2)",
            Self::Muted => "var(--sk-ink-muted)",
            Self::Accent => "var(--sk-accent)",
            Self::Info => "var(--sk-info)",
            Self::Good => "var(--sk-good)",
            Self::Warn => "var(--sk-warn)",
            Self::Caution => "var(--sk-caution)",
            Self::Bad => "var(--sk-bad)",
        }
    }

    /// The colour a mark of this tone is drawn in: warning and error draw in their mark
    /// step, not their text step.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Current => "currentColor",
            Self::Warn => "var(--sk-warn-mark)",
            Self::Bad => "var(--sk-bad-mark)",
            other => other.ink(),
        }
    }
}

/// A short framed word's tone: its edge and its word.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TagTone {
    #[default]
    Neutral,
    Good,
    Warn,
    Caution,
}

impl TagTone {
    pub fn name(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Good => "good",
            Self::Warn => "warn",
            Self::Caution => "caution",
        }
    }
}

fn in_path<T: wasm_bindgen::JsCast>(event: &web_sys::Event) -> bool {
    use wasm_bindgen::JsCast as _;
    event
        .composed_path()
        .iter()
        .any(|node| node.is_instance_of::<T>())
}

/// Move keyboard focus without scrolling the page or any of the panes around it.
pub fn focus(element: &web_sys::HtmlElement) {
    let options = web_sys::FocusOptions::new();
    options.set_prevent_scroll(true);
    let _ = element.focus_with_options(&options);
}

/// An id an element can be named by, from words: lower case, every run of other
/// characters one hyphen.
pub fn slug(words: &str) -> String {
    let mut slug = String::with_capacity(words.len());
    for c in words.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

/// A handler that does what `held` says, if anything: what the holder of an optional
/// handler hands a control it draws.
pub fn forward<T: 'static>(held: Option<Callback<T>>) -> Callback<T> {
    Callback::new(move |value| {
        if let Some(held) = held {
            held.run(value);
        }
    })
}
