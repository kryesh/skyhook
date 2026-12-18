//! A turn that failed: the request it failed on and when, and what each run of its attempts
//! returned, the last, which ended it, in the error's tone; on a narrow screen each run's
//! attempts head its own wrapped error.

use leptos::prelude::*;
use skyhook_base::decode::Layer;

use crate::conversation::{Failure, Lapsed};

use super::{CardFrame, CardHeader, CodeBlock, CodeLine, Glyph, Span, Tone};

#[component]
pub fn FailureCard(
    failure: Failure,
    #[prop(into)] at: String,
    #[prop(into)] id: String,
    /// The sign-in it failed for lack of, while it has lapsed.
    #[prop(into)]
    lapsed: Signal<Option<Lapsed>>,
) -> impl IntoView {
    let lines = failure.lines();
    let width = lines
        .iter()
        .map(|(range, _)| range.chars().count())
        .max()
        .unwrap_or(0);
    let last = lines.len().saturating_sub(1);
    let tone = |at: usize| if at == last { Tone::Bad } else { Tone::Current };
    let wide: Vec<_> = (lines.iter().enumerate())
        .map(|(at, (range, error))| {
            let padded = match width {
                0 => String::new(),
                width => format!("{range:width$}   "),
            };
            CodeLine {
                spans: vec![
                    Span::new(padded).tone(Tone::Muted),
                    Span::new(error.clone()).tone(tone(at)),
                ],
                mark: None,
            }
        })
        .collect();
    let stacked: Vec<_> = (lines.iter().enumerate())
        .flat_map(|(at, (range, error))| {
            let range = (!range.is_empty()).then(|| CodeLine {
                spans: vec![Span::new(range.clone()).tone(Tone::Muted)],
                mark: None,
            });
            let error = CodeLine {
                spans: vec![Span::new(error.clone()).tone(tone(at))],
                mark: None,
            };
            range.into_iter().chain([error])
        })
        .collect();
    view! {
        <CardFrame labelled=id.clone()>
            <CardHeader glyph=Glyph::Failed id=id.clone() title=skyhook_display::words::TURN_FAILED text=failure.summary().unwrap_or_default() meta=at/>
            <div class="failure-card-body">
                <div class="failure-card-wide"><CodeBlock code=wide plain=true/></div>
                <div class="failure-card-narrow"><CodeBlock code=stacked plain=true wrap=true/></div>
                {move || lapsed.get().map(|lapsed| view! {
                    <p class="failure-card-lapsed">
                        {match lapsed.layer {
                            Layer::User => "Your ",
                            Layer::System => "The shared ",
                        }}
                        <span class="failure-card-provider">{lapsed.provider.to_string()}</span>
                        " sign-in has lapsed."
                        {lapsed.signs_in.then(|| view! {
                            " "<a href="settings/providers" class="failure-card-sign-in">"Sign in again"</a>
                        })}
                    </p>
                })}
            </div>
        </CardFrame>
    }
}
