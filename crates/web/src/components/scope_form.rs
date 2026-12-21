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
        let label_id = format!("scope-{at}-label");
        let control = match &field.kind {
            FieldKind::Choice(choice) => {
                let value = Memo::new(move |_| {
                    fields.with(|fields| match fields.get(at) {
                        Some(ScopeValue::Choice(index)) => Some(*index),
                        _ => None,
                    })
                });
                let options = (choice.options().iter().enumerate())
                    .map(|(index, option)| Segment::new(index, option.clone()))
                    .collect::<Vec<_>>();
                let pick = move |index| answer.run((at, Answer::Choice(index)));
                view! {
                    <Segmented attr:aria-labelledby=label_id.clone() size=Size::Form options=options value=value on_change=pick/>
                }
                .into_any()
            }
            FieldKind::Integer { .. } => {
                let value = Memo::new(move |_| {
                    fields.with(|fields| match fields.get(at) {
                        Some(ScopeValue::Number { text, .. }) => text.clone(),
                        _ => String::new(),
                    })
                });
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
                <SectionLabel text=field.name.clone() level=None id=label_id/>
                {control}
            </div>
        }
    });
    view! { <fieldset class="scope-form">{controls.collect_view()}</fieldset> }
}
