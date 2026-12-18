//! The client the server serves.

#[cfg(target_arch = "wasm32")]
fn main() {
    leptos::mount::mount_to_body(skyhook_web::App);
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {}
