//! The product a new session is of, each offered as a card with its badge. Its holder owns
//! the choice.

use leptos::prelude::*;

use super::{Badge, OptionCard, SectionLabel};

/// A product as a picker offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct Product {
    pub key: String,
    pub title: String,
    pub badge: Option<Badge>,
}

#[component]
pub fn ProductPicker(
    products: Vec<Product>,
    #[prop(into)] value: Signal<Option<String>>,
    #[prop(into)] on_pick: Callback<String>,
) -> impl IntoView {
    view! {
        <fieldset class="product-picker">
            <legend class="product-picker-legend"><SectionLabel text="Product" level=None/></legend>
            <div class="product-picker-cards">
                {products
                    .into_iter()
                    .map(|product| {
                        let key = product.key;
                        let selected = {
                            let key = key.clone();
                            Signal::derive(move || value.with(|value| value.as_deref() == Some(key.as_str())))
                        };
                        view! {
                            <OptionCard
                                title=product.title
                                badge=product.badge
                                selected=selected
                                group="product"
                                value=key.clone()
                                on_pick=Callback::new(move |()| on_pick.run(key.clone()))
                            />
                        }
                    })
                    .collect_view()}
            </div>
        </fieldset>
    }
}
