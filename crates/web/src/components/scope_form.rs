//! A product's per-session options: the catalog supplies the controls, the draft their
//! values and any errors.

use leptos::prelude::*;
use skyhook_display::product::form::{FieldKind, ScopeForm};

use crate::draft::{Answer, ScopeValue};

use super::{Field, SectionLabel, Segment, Segmented, Size};

pub fn scope_fields(
    form: &ScopeForm,
    fields: Memo<Vec<ScopeValue>>,
    answer: Callback<(usize, Answer)>,
) -> impl IntoView + use<> {
    let controls = (form.fields.iter().enumerate()).map(|(at, field)| {
        let value = Memo::new(move |_| {
            fields.with(|fields| match fields.get(at) {
                Some(ScopeValue::Choice(index)) => index.to_string(),
                Some(ScopeValue::Number { text, .. }) => text.clone(),
                None => String::new(),
            })
        });
        let control = match &field.kind {
            FieldKind::Choice(choice) => {
                let options = (choice.options().iter().enumerate())
                    .map(|(at, option)| Segment::new(at.to_string(), option.clone()))
                    .collect::<Vec<_>>();
                let pick = move |picked: String| {
                    if let Ok(index) = picked.parse() {
                        answer.run((at, Answer::Choice(index)));
                    }
                };
                view! { <Segmented size=Size::Form options=options value=value on_change=pick/> }
                    .into_any()
            }
            FieldKind::Integer { .. } => {
                let error = Memo::new(move |_| {
                    fields.with(|fields| match fields.get(at) {
                        Some(ScopeValue::Number { value, .. }) => value.as_ref().err().cloned(),
                        _ => None,
                    })
                });
                view! {
                    <span class="scope-form-number">
                        <Field
                            id=format!("scope-{at}-value")
                            input_type="number"
                            numeric=true
                            value=value
                            error=error
                            mono=true
                            on_change=move |text| answer.run((at, Answer::Number(text)))
                        />
                    </span>
                }
                .into_any()
            }
        };
        view! {
            <div class="scope-form-field">
                <SectionLabel text=field.name.clone() level=None id=format!("scope-{at}-label")/>
                {control}
            </div>
        }
    });
    view! { <fieldset class="scope-form">{controls.collect_view()}</fieldset> }
}
