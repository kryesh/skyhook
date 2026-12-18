//! The documentation alone, as a site any static host serves: the public site.

#[cfg(target_arch = "wasm32")]
fn main() {
    leptos::mount::mount_to_body(skyhook_web::DocsSite);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {}
