//! Open rows share a job's output across the session's panes. Each reader may also
//! ask for the rest of a text field, followed page by page until that row closes.

use leptos::prelude::*;
use skyhook_base::job::JobId;
use skyhook_display::job::RunTiming;
use skyhook_display::job::shown::OUTPUT;
use skyhook_display::remote::Viewer;
use skyhook_display::tool::hints::{Hints, reaches};
use skyhook_display::words::Precision;
use skyhook_display::{Inspected, Output, OutputPush};
use skyhook_media::{AttachmentRef, ImageRef};

use crate::components::{
    Button, Confirm, Image, Size, ToolArguments, ToolSection, Variant, output_part,
};
use crate::conversation::tools::{
    OpenOutputs, OutputPart, ToolRow, field_language, output, page, returned as returned_parts,
};

use super::{Live, Shown, pictures::Source};

/// The call and its result in both the conversation and Jobs.
#[component]
pub fn ToolDetails(row: Memo<Option<ToolRow>>) -> impl IntoView {
    let shown = expect_context::<Shown>();
    // When the job ends, dismiss any outstanding confirmation along with its button.
    let cancellable = Memo::new(move |_| row.with(|row| row.as_ref()?.cancellable()));
    view! {
        <div class="session-tool-details">
            <div class="session-tool-facts">
                {move || row.with(|row| Some(facts(shown, row.as_ref()?)))}
                {move || cancellable.get().map(|job| cancel_job(shown, row, job))}
            </div>
            <ToolArguments row/>
            <RowOutput row/>
        </div>
    }
}

fn facts(shown: Shown, row: &ToolRow) -> impl IntoView + use<> {
    let started = match row.line.timing {
        RunTiming::Since(since) | RunTiming::Took { since, .. } => Some(format!(
            "Started {}",
            crate::page::local_time(since, Precision::Seconds)
        )),
        RunTiming::Unstarted => None,
    };
    let place = row.spec().and_then(|spec| {
        let workspace = spec.location.workspace.as_str();
        let host = row.line.summary.target.clone().or_else(|| shown.machine());
        // A fetch reaches out from a host, rather than working in a directory there.
        match (reaches(&spec.tool), host) {
            (true, Some(host)) => Some(format!("From {host}")),
            (true, None) => None,
            (false, Some(host)) => Some(format!("In {workspace} on {host}")),
            (false, None) => Some(format!("In {workspace}")),
        }
    });
    [started, place]
        .into_iter()
        .flatten()
        .map(|fact| view! { <span>{fact}</span> })
        .collect_view()
}

fn cancel_job(shown: Shown, row: Memo<Option<ToolRow>>, job: JobId) -> impl IntoView {
    let asking = RwSignal::new(None::<String>);
    let refused = RwSignal::new(None::<String>);
    let ask = move |()| {
        refused.set(None);
        asking.set(row.with_untracked(|row| {
            let row = row.as_ref()?;
            let (dir, subject) = row.line.summary.subject.first_line();
            Some(format!("{} {dir}{subject}", row.tool()))
        }));
    };
    let cancel = move |()| {
        shown.cancels.cancel(shown.live, job, refused, move || {
            asking.try_set(None);
        });
    };
    view! {
        <Button label="Cancel job" variant=Variant::Danger size=Size::Row on_press=ask/>
        {move || asking.get().map(|what| view! {
            <Confirm
                title=format!("Cancel job {job}?")
                text=what
                confirm="Cancel job"
                id="job-cancel"
                refused=refused
                on_confirm=cancel
                on_cancel=move |()| asking.set(None)
            />
        })}
    }
}

/// One owner per open job, independent of which row opened it first.
#[derive(Clone, Copy)]
pub(super) struct Outputs(StoredValue<OpenOutputs<(Owner, Whole)>, LocalStorage>);

#[derive(Clone, Copy)]
struct Whole {
    read: RwSignal<Option<Inspected>, LocalStorage>,
    refused: RwSignal<Option<String>>,
}

impl Outputs {
    pub(super) fn new() -> Self {
        Self(StoredValue::new_local(OpenOutputs::default()))
    }

    fn open(self, live: Live, job: JobId) -> Whole {
        let mut outputs = self.0.write_value();
        let (_, whole) = outputs.open(job, || {
            let owner = crate::page::unparented();
            let whole = owner.with(|| Whole::new(live, job));
            (owner, whole)
        });
        on_cleanup(move || {
            self.0.try_update_value(|outputs| outputs.close(job));
        });
        *whole
    }
}

impl Whole {
    fn new(live: Live, job: JobId) -> Self {
        let read = RwSignal::new_local(None);
        let refused = RwSignal::new(None);
        Effect::new(move |_| {
            refused.set(None);
            if let Some(viewer) = live.joined() {
                follow(viewer, Output::whole(job), refused, move |push| {
                    if let OutputPush::Replaced(view) | OutputPush::Followed(view) = push {
                        read.try_set(Some(view));
                    }
                });
            }
        });
        Self { read, refused }
    }
}

/// The effect that observes the viewer owns this subscription. Rejoining drops it
/// before starting another on the new viewer.
fn follow(
    viewer: Viewer,
    output: Output,
    refused: RwSignal<Option<String>>,
    mut fold: impl FnMut(OutputPush) + 'static,
) {
    crate::page::Tasks::here().spawn(async move {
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
    });
}

#[component]
fn RowOutput(row: Memo<Option<ToolRow>>) -> impl IntoView {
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
                    let parts = returned_parts(row.tool(), row.arguments(), returned);
                    Some(view! {
                        <ToolSection title=OUTPUT inline=true json>{parts.into_iter().map(output_part).collect_view()}</ToolSection>
                    })
                })}
                {images}
            </div>
        }.into_any();
    };
    let shared = shown.outputs.open(shown.live, job);
    let whole = shared.read;
    let paged = RwSignal::new_local(None::<Vec<String>>);
    let refused = RwSignal::new(None::<String>);
    let spec = Memo::new(move |_| row.with(|row| row.as_ref()?.spec().cloned()));
    // On rejoin, keep the text in place until its replacement catches up or ends.
    let asked = RwSignal::new(None::<Output>);
    Effect::new(move |_| {
        let Some(field) = asked.get() else { return };
        refused.set(None);
        let Some(viewer) = shown.live.joined() else {
            return;
        };
        let shown = paged.with_untracked(|paged| paged.as_ref().map_or(0, Vec::len));
        let mut copy = (shown > 0).then(Vec::new);
        follow(viewer, field, refused, move |push| {
            let (replaced, lines) = match push {
                OutputPush::Replaced(read) => (true, page(&read)),
                OutputPush::Followed(read) => (false, page(&read)),
                OutputPush::Ended(_) => (false, Vec::new()),
            };
            if let Some(held) = &mut copy {
                if replaced {
                    held.clear();
                }
                let ended = lines.is_empty() && !replaced;
                held.extend(lines);
                if held.len() >= shown || ended {
                    paged.try_set(copy.take());
                }
            } else if replaced {
                paged.try_set(Some(lines));
            } else {
                paged.try_update(|paged| paged.get_or_insert_default().extend(lines));
            }
        });
    });
    let ready = Memo::new(move |_| whole.with(Option::is_some));
    let live = Memo::new(move |_| {
        whole.with(|read| {
            read.as_ref()
                .is_some_and(|read| !read.view.state().is_terminal())
        })
    });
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
                let spec = spec.as_ref()?;
                Some(output(&spec.tool, &spec.arguments, read))
            })
        })
    });
    // What the job's own error leaves out of its child's failure.
    let untold = Memo::new(move |_| {
        let state = row.with(|row| Some(row.as_ref()?.line.status.state))?;
        let outlines = shown.live.outlines.read();
        outlines.untold(job, state).map(ToString::to_string)
    });
    let read_whole = move |()| {
        let Some(cut) = lines.with_untracked(|lines| lines.as_ref()?.1.clone()) else {
            return;
        };
        let mut field = Output::whole(job);
        field.field = Some(cut.field().clone());
        field.start = Some(1);
        asked.set(Some(field));
        paged.set(Some(Vec::new()));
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
                <ToolSection title=OUTPUT inline=true live json>
                    {move || {
                        let (parts, cut) = lines.get()?;
                        let more = cut.is_some() && paged.with(Option::is_none);
                        let parts = untold.get().map(OutputPart::Error).into_iter().chain(parts);
                        Some(view! {
                            {parts.map(output_part).collect_view()}
                            {more.then(|| view! {
                                <span class="session-output-more"><Button label="Show all of it" variant=Variant::Text size=Size::Row on_press=read_whole/></span>
                            })}
                        })
                    }}
                    {move || paged.with(|lines| {
                        let lines = lines.as_ref()?;
                        let field = asked.with(|asked| asked.as_ref()?.field.clone())?;
                        let language = spec.with(|spec| {
                            let spec = spec.as_ref()?;
                            field_language(Hints::new(&spec.tool, &spec.arguments), &field)
                        });
                        Some(view! {
                            {output_part(OutputPart::Label(format!("Full text · {field}")))}
                            {output_part(OutputPart::Text { text: lines.join("\n"), language })}
                        })
                    })}
                </ToolSection>
            </Show>
            {images}
            {move || refused.get().or_else(|| shared.refused.get()).map(|refused| view! { <span class="session-output-refused">{refused}</span> })}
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
