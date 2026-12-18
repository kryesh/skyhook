//! A product's badge, worn wherever the product is named, as its profile gives it; the
//! default product has none.

use leptos::prelude::*;
pub use skyhook_display::product::{Badge, BadgeTone};

#[component]
pub fn ProductBadge(badge: Badge) -> impl IntoView {
    let tone = match badge.tone {
        BadgeTone::Pink => "product-badge product-badge-pink",
        BadgeTone::Neutral => "product-badge product-badge-neutral",
    };
    view! { <span class=tone>{badge.label.to_string()}</span> }
}
