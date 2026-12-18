//! Connecting a first machine: the account's enrolment token, the daemon to download and
//! start with it, and a step that waits for the machine; its holder shows the new session's
//! form in its place once one connects. And an enrolment token as every screen that
//! connects a machine holds it.

use std::future::Future;

use leptos::prelude::*;
use skyhook_base::host::Platform;

use super::{
    DaemonDownload, Glyph, Level, Notice, NoticeTone, PageHeader, SectionLabel, Span, Step,
    StepSecret, StepState, Steps,
};
use skyhook_base::decode::Layer;

use crate::{api, page::Tasks};

/// The token that enrols a machine of a layer's, the account's own or the system's, as a
/// screen holds it: read, replaced as it is rotated, and why reading or replacing it was last
/// refused, until either answers.
#[derive(Clone, Copy)]
pub struct Enrolment {
    layer: Layer,
    pub token: RwSignal<String>,
    pub refused: RwSignal<Option<String>>,
    tasks: Tasks,
}

impl Enrolment {
    /// `layer`'s, asked for under the calling owner once it is read.
    pub fn new(layer: Layer) -> Self {
        Self {
            layer,
            token: RwSignal::new(String::new()),
            refused: RwSignal::new(None),
            tasks: Tasks::here(),
        }
    }

    pub fn read(self) {
        let layer = self.layer;
        self.take(async move {
            match layer {
                Layer::User => api::enrolment_token().await,
                Layer::System => api::machines_enrolment_token().await,
            }
        });
    }

    /// Replace it: the one it was enrols nothing more.
    pub fn rotate(self) {
        let layer = self.layer;
        self.take(async move {
            match layer {
                Layer::User => api::rotate_enrolment_token().await,
                Layer::System => api::rotate_machines_enrolment_token().await,
            }
        });
    }

    fn take(self, answer: impl Future<Output = Result<String, api::Failure>> + 'static) {
        self.tasks.spawn(async move {
            match answer.await {
                Ok(token) => {
                    self.refused.try_set(None);
                    self.token.try_set(token);
                }
                Err(failure) => drop(self.refused.try_set(Some(failure.said()))),
            }
        });
    }
}

#[component]
pub fn ConnectMachine(
    enrolment: Enrolment,
    #[prop(into)] masked: Signal<bool>,
    #[prop(into)] on_mask: Callback<bool>,
    platforms: Vec<Platform>,
    #[prop(into)] platform: Signal<Platform>,
    #[prop(into)] on_platform: Callback<Platform>,
    /// The address machines name the server by.
    #[prop(into)]
    server: String,
) -> impl IntoView {
    let steps = move || {
        let download = {
            let (platforms, server) = (platforms.clone(), server.clone());
            ViewFn::from(move || {
                view! { <DaemonDownload platforms=platforms.clone() platform=platform on_platform=on_platform server=server.clone()/> }
            })
        };
        let waiting = Step {
            state: StepState::Todo,
            status: Some((Glyph::Working, "Waiting for a machine".to_owned())),
            ..Step::default()
        };
        let steps = vec![
            Step {
                state: StepState::Done,
                secret: Some(StepSecret {
                    label: "Your enrolment token".to_owned(),
                    value: enrolment.token.into(),
                    rotating: "The current token stops enrolling new machines and clients."
                        .to_owned(),
                    masked,
                    on_mask,
                    on_rotate: Some(Callback::new(move |()| enrolment.rotate())),
                }),
                ..Step::default()
            },
            Step {
                text: Some(
                    "On the computer to connect, download the daemon and start it.".to_owned(),
                ),
                state: StepState::Current,
                body: Some(download),
                ..Step::default()
            },
            waiting,
        ];
        view! { <Steps steps=steps/> }
    };
    view! {
        <div class="connect-machine">
            <section aria-labelledby="connect-machine-title" class="connect-machine-section">
                <SectionLabel text="Machine" id="connect-machine-title"/>
                <div class="connect-machine-box">
                    <PageHeader level=Level::Section title="No machine connected"/>
                    {move || enrolment.refused.get().map(|said| view! { <Notice tone=NoticeTone::Bad spans=vec![Span::new(said)]/> })}
                    {steps}
                </div>
            </section>
        </div>
    }
}
