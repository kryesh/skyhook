//! Enrolment in Settings and New session. Only the optional download needs server metadata.

use leptos::prelude::*;
use skyhook_base::decode::Layer;

use super::{DaemonDownload, Glyph, Notice, NoticeTone, Span, Step, StepSecret, StepState, Steps};
use crate::{api, hosts::Downloads, page::Tasks};

#[component]
pub fn ConnectMachine(
    #[prop(into)] layer: Signal<Layer>,
    about: Memo<Option<api::Held>>,
) -> impl IntoView {
    let chosen = RwSignal::new(None);
    let download = move || {
        let about = about.read();
        let daemons = about.as_ref().map(|server| server.daemons.as_slice());
        match (about.as_ref(), Downloads::offered(daemons)) {
            (Some(server), Some(downloads)) => view! {
                <DaemonDownload downloads chosen server=server.daemon_server()/>
            }
            .into_any(),
            _ => "Use the daemon from the server release.".into_any(),
        }
    };
    let steps = move || {
        let layer = layer.get();
        // Scope reads and rotations to this owner, not to the download choices.
        let token = RwSignal::new(String::new());
        let refused = RwSignal::new(None::<String>);
        let tasks = Tasks::here();
        let read = move |rotate| {
            tasks.end();
            tasks.spawn(async move {
                match api::enrolment_token(layer, rotate).await {
                    Ok(value) => {
                        refused.set(None);
                        token.set(value);
                    }
                    Err(failure) => refused.set(Some(failure.said())),
                }
            });
        };
        read(false);
        let masked = RwSignal::new(true);
        let label = match layer {
            Layer::System => "System enrolment token",
            Layer::User => "Your enrolment token",
        };
        let steps = vec![
            Step {
                text: Some(label.to_owned()),
                state: StepState::Done,
                secret: Some(StepSecret {
                    label: label.to_owned(),
                    value: token.into(),
                    rotating:
                        "The current token stops enrolling new machines and tethered clients."
                            .to_owned(),
                    masked: masked.into(),
                    on_mask: Callback::new(move |next| masked.set(next)),
                    on_rotate: Some(Callback::new(move |()| read(true))),
                }),
                ..Step::default()
            },
            Step {
                text: Some(
                    "On the computer to connect, start the daemon with this token.".to_owned(),
                ),
                state: StepState::Current,
                body: Some(ViewFn::from(move || download)),
                ..Step::default()
            },
            Step {
                status: Some((Glyph::Working, "Waiting for a machine".to_owned())),
                ..Step::default()
            },
        ];
        view! {
            {move || refused.get().map(|said| view! { <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/> })}
            <Steps steps/>
        }
    };
    view! { <div class="connect-machine">{steps}</div> }
}
