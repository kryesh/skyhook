//! Switch directly to a draft of another product offered on machines.

use leptos::prelude::*;
use skyhook_display::{Offered, identity::HostName};

use crate::draft::Starter;

use super::{PickerButton, ProductBadge, SwitchItem, Switcher, SwitcherHandle};

const TITLE: &str = "Choose product";

#[component]
pub fn ProductPicker(
    #[prop(into)] offered: Signal<Vec<Offered>>,
    #[prop(into)] value: Signal<Option<HostName>>,
    /// Only the dropdown part of the sidebar's New session action.
    #[prop(optional)]
    compact: bool,
    #[prop(into)] on_pick: Callback<HostName>,
) -> impl IntoView {
    move || {
        let current = value.get()?;
        let (title, badge, multiple) = offered.with(|offered| {
            let item = Starter::Session
                .products(offered)
                .find(|item| item.profile.host == current)?;
            Some((
                item.profile.display_name.to_string(),
                item.profile.badge.clone(),
                Starter::Session.products(offered).nth(1).is_some(),
            ))
        })?;
        let badge = badge.map(|badge| view! { <ProductBadge badge/> });
        if !multiple {
            return (!compact).then(|| view! {
                <span class="product-picker-title">{badge}<span class="picker-value">{title}</span></span>
            }.into_any());
        }
        let handle = SwitcherHandle::anchored();
        let item = move |other: &Offered| {
            let product = &other.profile;
            let host = &product.host;
            let title = product.display_name.to_string();
            SwitchItem::new(
                host.clone(),
                format!("{title} {host}"),
                false,
                view! {
                    {product.badge.clone().map(|badge| view! { <ProductBadge badge/> })}
                    <span class="switcher-label">{title}</span>
                },
            )
        };
        let items = move || {
            offered.with(|offered| {
                Starter::Session
                    .products(offered)
                    .filter(|other| other.profile.host != current)
                    .map(item)
                    .collect()
            })
        };
        Some(
            view! {
                <PickerButton handle title=TITLE value=title.clone()>
                    {badge}
                    {(!compact).then(|| view! { <span class="picker-value">{title}</span> })}
                </PickerButton>
                <Switcher handle title=TITLE items on_pick/>
            }
            .into_any(),
        )
    }
}
