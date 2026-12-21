//! The root's queue in submission order. A row can only be taken back until a request
//! boundary claims it; it stays open for reading as its state changes.

use leptos::prelude::*;
use skyhook_display::agent::RowId;
use skyhook_display::session::{ObservedActivity, QueueState, QueuedRow};

use super::{Button, Disclosure, DisclosureStyle, Markdown, MarkdownSize, Size, Span, Variant};

#[component]
pub fn MessageQueue(
    activity: Memo<Option<ObservedActivity>>,
    #[prop(into)] can_edit: Signal<bool>,
    #[prop(into)] on_edit: Callback<RowId>,
    #[prop(into)] on_remove: Callback<RowId>,
) -> impl IntoView {
    let rows = move || {
        activity.with(|root| {
            root.as_ref()
                .map_or_else(Vec::new, |root| root.queued.clone())
        })
    };
    let paused = move || activity.with(|root| root.as_ref().is_some_and(|root| root.held));
    let draw = move |index: ReadSignal<usize>, row: QueuedRow| {
        let state = Memo::new(move |_| {
            activity
                .with(|root| root.as_ref()?.queued.get(index.get()).map(|row| row.state))
                .unwrap_or(row.state)
        });
        let open = RwSignal::new(false);
        let id = format!("queued-message-{}", row.id.0);
        let line = row.text.trim_start().lines().next().unwrap_or_default();
        let preview = match row.attachments {
            0 => line.to_owned(),
            1 => format!("[1 attachment] {line}"),
            count => format!("[{count} attachments] {line}"),
        };
        let summary = if line.is_empty() {
            view! { <span class="message-queue-attachments">{preview}</span> }.into_any()
        } else {
            view! {
                <Disclosure open=open summary=vec![Span::new(preview)] style=DisclosureStyle::Row
                    controls=id.clone() on_toggle=move |next| open.set(next)/>
            }
            .into_any()
        };
        let text = Signal::stored(row.text);
        view! {
            <li>
                <div class="message-queue-row">
                    <span class="message-queue-state">{move || match state.get() {
                        QueueState::Claimed => "Sending",
                        QueueState::Editing => "Editing",
                        QueueState::Waiting if paused() => "Paused",
                        QueueState::Waiting => "Queued",
                    }}</span>
                    {summary}
                    {move || (state.get() == QueueState::Waiting).then(|| view! {
                        <Button label="Edit" disabled=Signal::derive(move || !can_edit.get()) variant=Variant::Neutral size=Size::Row on_press=move |()| on_edit.run(row.id)/>
                        <Button label="Remove" variant=Variant::Neutral size=Size::Row on_press=move |()| on_remove.run(row.id)/>
                    })}
                </div>
                {move || open.get().then(|| view! {
                    <div id=id.clone() class="message-queue-body"><Markdown text=text size=MarkdownSize::Small/></div>
                })}
            </li>
        }
    };
    view! {
        <ol class="message-queue">
            <ForEnumerate each=rows key=|row| (row.id, row.text.clone(), row.attachments) children=draw/>
        </ol>
    }
}
