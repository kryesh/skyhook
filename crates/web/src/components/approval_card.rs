//! An approval an agent asks for: what it would do, on what and on which machine, the call
//! as the agent made it and what approving its proposed scope would grant; allowed once,
//! allowed for the proposed scope, or denied with a reason the agent is told. Among several,
//! where it stands and the way to the others. Compact, in a chat, it offers the scope in its
//! button's words where they name its one directory, else beside it as the full card does.

use leptos::prelude::*;
use serde_json::Value;
use skyhook_display::code::Language;
use skyhook_display::words::{ALLOW_SCOPE, APPROVAL_LIFETIME};

use crate::conversation::asking::{Approval, Grant, On};

use super::{
    Action, Button, CardFrame, CardHeader, Code, CodeBlock, Field, FieldNote, Glyph, IconName,
    SectionLabel, Size, Tag, TagTone, Variant,
};

/// What a person does with an approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approve {
    Once,
    Scope,
    Deny,
}

#[component]
pub fn ApprovalCard(
    approval: Approval,
    /// The agent that asks, by its name.
    #[prop(into)]
    from: String,
    /// The machine the session's root runs on, which a permission on it names.
    #[prop(into)]
    machine: Signal<Option<String>>,
    /// Where it stands among the approvals asked, and how many there are.
    #[prop(into)]
    position: Signal<(usize, usize)>,
    #[prop(optional)] compact: bool,
    #[prop(into)] reason: Signal<String>,
    #[prop(into)] on_reason: Callback<String>,
    /// Why the reason was refused.
    #[prop(into)]
    refused: Signal<Option<String>>,
    /// Its answer is out, which takes no other until it comes back.
    #[prop(optional, into)]
    busy: Signal<bool>,
    #[prop(into)] on_answer: Callback<Approve>,
    /// Told to show the previous approval, or the next.
    #[prop(into)]
    on_step: Callback<bool>,
) -> impl IntoView {
    let meta = Signal::derive(move || match position.get() {
        (index, total) if total > 1 => format!("{index} of {total}"),
        _ => String::new(),
    });
    let nav = Signal::derive(move || match position.get().1 > 1 {
        true => vec![
            Action {
                icon: Some(IconName::ChevronLeft),
                icon_only: true,
                on_press: Some(Callback::new(move |()| on_step.run(false))),
                ..Action::new("Previous", Variant::Neutral)
            },
            Action {
                icon: Some(IconName::ChevronRight),
                icon_only: true,
                on_press: Some(Callback::new(move |()| on_step.run(true))),
                ..Action::new("Next", Variant::Neutral)
            },
        ],
        false => Vec::new(),
    });
    let on = move |root: bool| Signal::derive(move || machine.get().filter(|_| root));
    let permissions = (approval.permissions.iter())
        .map(|permission| {
            view! {
                <div class="approval-card-asks">
                    <span class="approval-card-action">{format!("{}:", permission.title)}</span>
                    {on_words(&permission.on, on(permission.on.root))}
                    {permission.outside.then(|| view! { <Tag text="Outside workspace" tone=TagTone::Warn/> })}
                </div>
            }
        })
        .collect_view();
    let call = Code::Text {
        text: call(&approval.tool, &approval.arguments),
        language: Some(Language::Named("js".to_owned())),
        mark: None,
    };
    let scope = approval.scope;
    let allow_all = match scope.as_slice() {
        [grant] if grant.under => Some(format!(
            "Allow all of {} {APPROVAL_LIFETIME}",
            grant.on.subject
        )),
        _ => None,
    };
    let scoped = !scope.is_empty();
    // Compact, a button naming its one directory says the scope; one that does not leaves
    // it to these lines.
    let scope_lines = (scoped && !(compact && allow_all.is_some())).then(|| {
        (scope.iter())
            .map(|grant| view! { <span>{scope_words(grant, on(grant.on.root), true)}</span> })
            .collect_view()
    });
    let answer = move |approve| Callback::new(move |()| on_answer.run(approve));
    let reason_field = move || {
        view! {
            <div class="approval-card-reason">
                <Field
                    id="approval-reason"
                    placeholder="Reason, if you deny"
                    size=Size::Form
                    value=reason
                    error=Signal::derive(move || refused.get())
                    on_change=on_reason
                />
            </div>
        }
    };
    let scope_label = (allow_all.filter(|_| compact)).unwrap_or_else(|| ALLOW_SCOPE.to_owned());
    view! {
        <CardFrame labelled="approval-title">
            <CardHeader glyph=Glyph::Needs id="approval-title" title="Approval needed" text=if compact { String::new() } else { format!("from {from}") } meta=meta actions=nav/>
            <div class="approval-card-body">
                {permissions}
                {(!compact).then(|| view! { <CodeBlock code=call/> })}
                {scope_lines.map(|lines| view! {
                    <div class="approval-card-scope">
                        <SectionLabel text="Proposed scope" level=Some(3)/>
                        {lines}
                    </div>
                })}
                <div class="approval-card-actions">
                    <Button label="Allow once" variant=Variant::Primary size=Size::Form disabled=busy on_press=answer(Approve::Once)/>
                    {scoped.then(|| view! { <Button label=scope_label.clone() variant=Variant::Secondary size=Size::Form disabled=busy on_press=answer(Approve::Scope)/> })}
                    <span class="approval-card-gap"></span>
                    {(!compact).then(reason_field)}
                    <Button label="Deny" variant=Variant::Danger size=Size::Form disabled=busy on_press=answer(Approve::Deny)/>
                </div>
                {move || refused.get().filter(|_| compact).map(|refused| view! { <FieldNote id="approval-reason-note" text=refused error=true/> })}
            </div>
        </CardFrame>
    }
}

/// What a grant lets an agent do, as words: its verb, what it is used on in the code face,
/// everything under it where it covers that, and the machine it is on, until the session
/// unloads where it is a proposal.
pub fn scope_words(
    grant: &Grant,
    machine: Signal<Option<String>>,
    proposed: bool,
) -> impl IntoView + use<> {
    let (under, target) = (grant.under, grant.on.target.clone());
    let rest = move || {
        let mut rest = String::new();
        if under {
            rest.push_str(" and everything under it");
        }
        if let Some(target) = &target {
            rest.push_str(&format!(", on {target}"));
        }
        if let Some(machine) = machine.get() {
            rest.push_str(&format!(", on {machine}"));
        }
        if proposed {
            rest.push_str(&format!(", {APPROVAL_LIFETIME}."));
        }
        rest
    };
    view! {
        <span>{format!("{} ", grant.verb)}</span>
        <code class="approval-card-path">{grant.on.subject.clone()}</code>
        <span>{rest}</span>
    }
}

/// What a permission is used on, in the code face, then the target or the machine it is on.
fn on_words(on: &On, machine: Signal<Option<String>>) -> impl IntoView + use<> {
    let target = on.target.clone();
    let place = move || target.clone().or_else(|| machine.get());
    view! {
        <code class="approval-card-path">{on.subject.clone()}</code>
        {move || place().map(|place| view! {
            <span>"on"</span>
            <span class="approval-card-machine">{place}</span>
        })}
    }
}

/// The call as the agent made it, as JavaScript: its tool, then one argument a line, a nested
/// object kept on its argument's line.
fn call(tool: &str, arguments: &Value) -> String {
    let mut lines = vec![format!("{tool}({{")];
    if let Value::Object(arguments) = arguments {
        let last = arguments.len().saturating_sub(1);
        for (at, (key, value)) in arguments.iter().enumerate() {
            let comma = if at == last { "" } else { "," };
            lines.push(format!("  {key}: {}{comma}", written(value)));
        }
    }
    lines.push("})".to_owned());
    lines.join("\n")
}

fn written(value: &Value) -> String {
    match value {
        Value::String(text) => format!("{text:?}"),
        Value::Object(members) => {
            let members = (members.iter()).map(|(key, value)| format!("{key}: {}", written(value)));
            format!("{{ {} }}", members.collect::<Vec<_>>().join(", "))
        }
        value => value.to_string(),
    }
}
