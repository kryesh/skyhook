//! What an opened tool row shows of its job's output, followed while the row is open and let
//! go as it closes: the output as it stands, and, where it holds only part of a text field,
//! the whole field page by page once a person asks; and the images its call returned, as
//! the session holds them.

use leptos::prelude::*;
use skyhook_display::job::shown::OUTPUT;
use skyhook_display::remote::Viewer;
use skyhook_display::tool::hints::Hints;
use skyhook_display::{Inspected, Output, OutputPush};
use skyhook_media::{AttachmentRef, ImageRef};

use crate::components::{Button, Image, Size, ToolArguments, ToolSection, Variant, output_part};
use crate::conversation::tools::{
    OutputPart, ToolRow, field_language, output, page, returned as returned_parts,
};

use super::{Shown, pictures::Source};

/// The call and its result in both the conversation and Jobs.
#[component]
pub fn ToolDetails(
    row: Memo<Option<ToolRow>>,
    /// Whether what follows is pushed while the row is open; let go, what it holds stays.
    #[prop(optional, into)]
    followed: Option<Signal<bool>>,
) -> impl IntoView {
    view! {
        <ToolArguments row/>
        <RowOutput row followed/>
    }
}

#[component]
fn RowOutput(row: Memo<Option<ToolRow>>, followed: Option<Signal<bool>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    let job = row.with_untracked(|row| row.as_ref().and_then(ToolRow::job_id));
    let images = Memo::new(move |_| row.with(|row| row.as_ref().map(|row| row.images.clone())));
    let images = move || {
        (images.get().unwrap_or_default().into_iter())
            .map(held)
            .collect_view()
    };
    let Some(job) = job else {
        // A call no job ran shows what it returned, once it has.
        let json = Signal::derive(move || {
            row.with(|row| {
                row.as_ref()
                    .and_then(|r| r.returned.as_ref())
                    .map(|value| format!("{value:#}"))
                    .unwrap_or_default()
            })
        });
        return view! {
            <div class="session-output">
                {move || row.with(|row| {
                    let row = row.as_ref()?;
                    let returned = row.returned.as_ref()?;
                    let parts = returned_parts(&row.tool, &row.arguments, returned);
                    Some(view! {
                        <ToolSection title=OUTPUT json>{parts.into_iter().map(output_part).collect_view()}</ToolSection>
                    })
                })}
                {images}
            </div>
        }.into_any();
    };
    let whole = RwSignal::new_local(None::<Inspected>);
    let paged = RwSignal::new_local(None::<Vec<String>>);
    let refused = RwSignal::new(None::<String>);
    let spec = Memo::new(move |_| {
        row.with(|row| {
            row.as_ref()
                .map(|row| (row.tool.clone(), row.arguments.clone()))
        })
    });
    // Followed for as long as the row is open, on the viewer the session is joined by:
    // dropping a subscription lets it go. Each is held by the row, whoever asked for it, so
    // a read asked by a press outlives the press, and each is followed again as the session
    // is joined again.
    let follows = crate::page::Tasks::here();
    let let_go = move || follows.end();
    let follow = move |viewer: Viewer, output: Output, fold: Box<dyn Fn(OutputPush)>| {
        let work = async move {
            let (first, mut subscription) = match viewer.follow_output(output).await {
                Ok(followed) => followed,
                Err(refusal) => {
                    refused.try_set(Some(refusal.to_string()));
                    return;
                }
            };
            fold(OutputPush::Replaced(first));
            while let Ok(push) = subscription.recv().await {
                let ended = matches!(push, OutputPush::Ended(_));
                fold(push);
                if ended {
                    return;
                }
            }
        };
        follows.spawn(work);
    };
    let whole_of = move |viewer: Viewer| {
        let fold = move |push| match push {
            OutputPush::Replaced(read) | OutputPush::Followed(read) => {
                drop(whole.try_set(Some(read)))
            }
            OutputPush::Ended(_) => {}
        };
        follow(viewer, Output::whole(job), Box::new(fold));
    };
    // The field read whole, once asked.
    let asked = StoredValue::new(None::<Output>);
    // Read again as the session is joined again, the field is read into a copy beside what
    // is shown, which takes its place once it holds as much or the read ends: what the
    // reader looks at stays where it is.
    let pages_of = move |viewer: Viewer, field: Output, again: bool| {
        let copy = StoredValue::new_local(again.then(Vec::<String>::new));
        let shown_so_far = move || paged.with_untracked(|paged| paged.as_ref().map_or(0, Vec::len));
        let fold = move |push| {
            let (replaced, lines) = match push {
                OutputPush::Replaced(read) => (true, page(&read)),
                OutputPush::Followed(read) => (false, page(&read)),
                OutputPush::Ended(_) => (false, Vec::new()),
            };
            let ended = lines.is_empty() && !replaced;
            let copied = copy.try_update_value(|copy| {
                let copy = copy.as_mut()?;
                if replaced {
                    copy.clear();
                }
                copy.extend(lines.iter().cloned());
                Some(copy.len())
            });
            match copied.flatten() {
                Some(held) if held >= shown_so_far() || ended => {
                    let whole = copy.try_update_value(Option::take).flatten();
                    paged.try_set(whole);
                }
                Some(_) => {}
                None if replaced => drop(paged.try_set(Some(lines))),
                None => drop(paged.try_update(|paged| paged.get_or_insert_default().extend(lines))),
            }
        };
        follow(viewer, field, Box::new(fold));
    };
    Effect::new(move |_| {
        let viewer = shown.live.joined();
        let following = followed.is_none_or(|followed| followed.get());
        let_go();
        refused.set(None);
        let Some(viewer) = viewer.filter(|_| following) else {
            return;
        };
        whole_of(viewer.clone());
        if let Some(field) = asked.get_value() {
            pages_of(viewer, field, true);
        }
    });
    let ready = Memo::new(move |_| whole.with(Option::is_some));
    let json = Signal::derive(move || {
        whole.with(|read| {
            read.as_ref()
                .map(|read| serde_json::to_string_pretty(&read.view).expect("job view is JSON"))
                .unwrap_or_default()
        })
    });
    let lines = Memo::new(move |_| {
        whole.with(|read| {
            let read = read.as_ref()?;
            spec.with(|spec| {
                let (tool, arguments) = spec.as_ref()?;
                Some(output(tool, arguments, read))
            })
        })
    });
    let read_whole = move |()| {
        let Some(cut) = lines.with_untracked(|lines| lines.as_ref()?.1.clone()) else {
            return;
        };
        let mut field = Output::whole(job);
        field.field = Some(cut.field().clone());
        field.start = Some(1);
        asked.set_value(Some(field.clone()));
        paged.set(Some(Vec::new()));
        if let Some(viewer) = shown.live.viewer() {
            pages_of(viewer, field, false);
        }
    };
    // A child agent's row leads to its conversation.
    let child = Memo::new(move |_| shown.live.child(job));
    view! {
        <div class="session-output">
            {move || child.get().map(|agent| {
                let label = format!("Show {}", shown.live.name(&agent));
                view! {
                    <span class="session-output-more">
                        <Button label=label variant=Variant::Text size=Size::Row on_press=move |()| shown.open_agent(agent.clone())/>
                    </span>
                }
            })}
            <Show when=move || ready.get()>
                <ToolSection title=OUTPUT json>
                    {move || {
                        let (parts, cut) = lines.get()?;
                        let more = cut.is_some() && paged.with(Option::is_none);
                        Some(view! {
                            {parts.into_iter().map(output_part).collect_view()}
                            {more.then(|| view! {
                                <span class="session-output-more"><Button label="Show all of it" variant=Variant::Text size=Size::Row on_press=read_whole/></span>
                            })}
                        })
                    }}
                    {move || paged.with(|lines| {
                        let lines = lines.as_ref()?;
                        let field = asked.with_value(|asked| asked.as_ref()?.field.clone())?;
                        let language = spec.with(|spec| {
                            let (tool, arguments) = spec.as_ref()?;
                            field_language(Hints::new(tool, arguments), &field)
                        });
                        Some(view! {
                            {output_part(OutputPart::Label(format!("Full text · {field}")))}
                            {output_part(OutputPart::Text { text: lines.join("\n"), language })}
                        })
                    })}
                </ToolSection>
            </Show>
            {images}
            {move || refused.get().map(|refused| view! { <span class="session-output-refused">{refused}</span> })}
        </div>
    }
    .into_any()
}

/// What a message attaches: an image as it is held, a text by the name of its file.
pub fn attachment(attachment: AttachmentRef) -> AnyView {
    match attachment {
        AttachmentRef::Image(image) => held(image),
        AttachmentRef::Text(text) => {
            let name = text.file.unwrap_or_else(|| "Pasted text".to_owned());
            view! { <span class="session-attached">{name}</span> }.into_any()
        }
    }
}

/// An image the session holds, drawn from what the screen read of it.
fn held(image: ImageRef) -> AnyView {
    let shown = expect_context::<Shown>();
    let alt = image.file.clone().unwrap_or_default();
    let source = shown.pictures.shown(Source::Held(image));
    view! { <Image source=source alt=alt/> }.into_any()
}
