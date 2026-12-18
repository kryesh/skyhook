//! What a new session gets: what its mode grants its root, the models its agents may choose
//! for their children where it runs on a delegation, and the MCP servers it gets, each
//! turned on or off here. Its holder owns which are on.

use leptos::prelude::*;

use super::{Control, Field, SectionLabel, Tag, slug};

#[component]
pub fn NewSessionSummary(
    #[prop(into)] mode: Signal<String>,
    /// What the mode grants a new session's root.
    #[prop(into)]
    capabilities: Signal<Vec<String>>,
    /// The delegation it runs on and the models it offers its agents, where it runs on one
    /// that offers any.
    #[prop(into)]
    children: Signal<Option<(String, Vec<String>)>>,
    /// Each MCP server offered, and whether the session gets it.
    #[prop(into)]
    servers: Signal<Vec<(String, bool)>>,
    #[prop(into)] on_server: Callback<(String, bool)>,
) -> impl IntoView {
    let tags = |names: Vec<String>| {
        names
            .into_iter()
            .map(|name| view! { <Tag text=name mono=true/> })
            .collect_view()
    };
    let names = Memo::new(move |_| {
        servers.with(|servers| {
            servers
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        })
    });
    view! {
        <aside class="new-session-summary">
            <section class="new-session-summary-section">
                <SectionLabel text=Signal::derive(move || format!("Capabilities · {}", mode.get()))/>
                <div class="new-session-summary-tags">{move || tags(capabilities.get())}</div>
            </section>
            {move || children.get().map(|(delegation, models)| view! {
                <section class="new-session-summary-section">
                    <SectionLabel text=format!("Child models · {delegation}")/>
                    <div class="new-session-summary-tags">{tags(models)}</div>
                </section>
            })}
            {move || names.with(|names| !names.is_empty()).then(|| view! {
                <fieldset class="new-session-summary-servers">
                    <legend class="new-session-summary-legend"><SectionLabel text="MCP servers" level=None/></legend>
                    <For each=move || names.get() key=Clone::clone let:name>
                        {
                            let on = {
                                let name = name.clone();
                                Signal::derive(move || servers.with(|servers| servers.iter().any(|(held, on)| *held == name && *on)))
                            };
                            let id = format!("mcp-{}", slug(&name));
                            let toggled = name.clone();
                            view! {
                                <Field
                                    label=name
                                    control=Control::Checkbox
                                    id=id
                                    checked=on
                                    mono=true
                                    on_toggle=move |next: bool| on_server.run((toggled.clone(), next))
                                />
                            }
                        }
                    </For>
                </fieldset>
            })}
        </aside>
    }
}
