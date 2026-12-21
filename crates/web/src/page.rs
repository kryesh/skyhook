//! What the server wrote into the page as it served it, and what the page keeps of itself
//! across a reload.

mod history;

pub use history::{BrowserRouter, History, follows, redirect};

use chrono::Local;
use leptos::prelude::Owner;
use skyhook_display::wire::Build;
use skyhook_display::words::{self, Precision};
use wasm_bindgen::JsCast as _;
use web_sys::{HtmlMetaElement, Url, Window};

fn window() -> Window {
    web_sys::window().expect("the client runs in a window")
}

/// The page's base, which every path the page asks for is under: `/`, or the path the
/// server is published at and `/`.
pub fn base() -> Url {
    let document = window().document().expect("a window has a document");
    let base = document.base_uri().ok().flatten().unwrap_or_default();
    Url::new(&base).expect("a document's base is a URL")
}

/// The build of this page, as its server wrote it.
pub fn build() -> Build {
    let document = window().document().expect("a window has a document");
    let meta = document
        .query_selector("meta[name=skyhook-build]")
        .ok()
        .flatten();
    let content = meta.and_then(|meta| meta.dyn_into::<HtmlMetaElement>().ok());
    let content = content.map(|meta| meta.content()).unwrap_or_default();
    content
        .parse()
        .expect("the server writes its build into the page")
}

/// The host the page was loaded from, as its address names it.
pub fn host() -> String {
    window().location().host().unwrap_or_default()
}

/// The URL of the server's display endpoint.
pub fn display() -> String {
    let url = Url::new_with_base("display", &base().href()).expect("a path under a URL is one");
    let secure = url.protocol() == "https:";
    url.set_protocol(if secure { "wss:" } else { "ws:" });
    url.href()
}

/// Take the kind of refusal a failed single sign-on sent the browser back with, leaving
/// the address without it.
pub fn take_sign_in_refusal() -> Option<String> {
    let window = window();
    let location = window.location();
    let url = Url::new(&location.href().ok()?).ok()?;
    let kind = url.search_params().get("sign_in")?;
    url.search_params().delete("sign_in");
    if let Ok(history) = window.history() {
        let _ = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&url.href()));
    }
    Some(kind)
}

/// Ask the owners of local work only when a new build arrives, not on
/// every keystroke. Checks live as long as the drafts they describe.
#[derive(Clone, Copy, Default)]
pub struct Edits(leptos::prelude::StoredValue<Vec<leptos::prelude::Signal<bool>>>);

impl Edits {
    pub fn any(self) -> bool {
        use leptos::prelude::*;
        self.0
            .with_value(|checks| checks.iter().any(GetUntracked::get_untracked))
    }
}

pub fn protect(unfinished: impl Fn() -> bool + Send + Sync + 'static) {
    use leptos::prelude::*;
    let Edits(checks) = expect_context();
    let check = Signal::derive(unfinished);
    checks.update_value(|all| all.push(check));
    on_cleanup(move || {
        checks.try_update_value(|all| all.retain(|held| *held != check));
    });
}

/// Where a page told to load the server's build keeps which build it loaded for.
const RELOADED: &str = "skyhook.reloaded";

/// How long after an automatic reload, with no connection held since, another build is
/// taken for one the page cannot load.
const RELOAD_SPELL_MS: f64 = 60_000.0;

/// Load the page again for the server's build, unless this tab did so within the last
/// minute and has held no connection since, or cannot keep the time it did:
/// whether it reloads. It reloads at most once a minute however the builds it meets
/// change from one load to the next.
pub fn reload() -> bool {
    let window = window();
    let Some(storage) = window.session_storage().ok().flatten() else {
        return false;
    };
    let now = js_sys::Date::now();
    let last = storage.get_item(RELOADED).ok().flatten();
    let recent = last.and_then(|last| last.parse::<f64>().ok());
    if recent.is_some_and(|last| now - last < RELOAD_SPELL_MS)
        || storage.set_item(RELOADED, &now.to_string()).is_err()
    {
        return false;
    }
    window.location().reload().is_ok()
}

/// `ms` (epoch milliseconds) on the reader's clock: the time alone today, with its date on
/// another day.
pub fn local_time(ms: i64, precision: Precision) -> String {
    words::local_time(ms, Local::now().date_naive(), &Local, precision)
}

/// Load the page again, as its reader asks.
pub fn load_again() {
    let _ = window().location().reload();
}

/// The page speaks its server's build: a later one is told to load once again.
pub fn speaks_servers_build() {
    let storage = window().session_storage().ok().flatten();
    if let Some(storage) = storage {
        let _ = storage.remove_item(RELOADED);
    }
}

/// What this browser keeps for the page under `key`, if it keeps anything: a reader's
/// choice, which the server keeps none of.
pub fn kept(key: &str) -> Option<String> {
    window()
        .local_storage()
        .ok()
        .flatten()?
        .get_item(key)
        .ok()
        .flatten()
}

/// Keep `value` under `key` in this browser.
pub fn keep(key: &str, value: &str) {
    if let Some(storage) = window().local_storage().ok().flatten() {
        let _ = storage.set_item(key, value);
    }
}

/// Send the browser to `path` under the page's base, leaving the page.
pub fn leave_for(path: &str) {
    let url = Url::new_with_base(path, &base().href()).expect("a path under a URL is one");
    let _ = window().location().assign(&url.href());
}

/// The pause before asking the server again after it did not answer, which doubles each
/// time up to the longest.
pub struct Pause(i32);

impl Pause {
    const FIRST_MS: i32 = 500;
    const LONGEST_MS: i32 = 30_000;

    pub fn new() -> Self {
        Self(Self::FIRST_MS)
    }

    pub fn reset(&mut self) {
        self.0 = Self::FIRST_MS;
    }

    pub async fn wait(&mut self) {
        wait(self.0).await;
        self.0 = (self.0 * 2).min(Self::LONGEST_MS);
    }
}

/// Once `ms` milliseconds have passed.
pub async fn wait(ms: i32) {
    let waited = js_sys::Promise::new(&mut |resolve, _| {
        let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(waited).await;
}

/// Begin the write during the click. The clipboard is absent outside secure contexts.
pub fn copy(text: &str) -> Option<wasm_bindgen_futures::JsFuture> {
    let clipboard = window().navigator().clipboard();
    (!clipboard.is_undefined()).then(|| clipboard.write_text(text).into())
}

/// An owner with no parent: what is made under it goes only as it is cleaned up, and
/// letting it go leaves nothing behind in the owner current as it was made, which a child
/// would (each child is listed in its parent until the parent is cleaned up).
pub fn unparented() -> Owner {
    let current = Owner::current();
    if let Some(current) = current.clone() {
        current.unset();
    }
    let unparented = Owner::new();
    if let Some(current) = current {
        current.set();
    }
    unparented
}

/// Where a screen's requests run: each dropped, wherever it waits, as the owner that made
/// the screen is cleaned up, so nothing a request does once answered reads or writes what
/// its screen held after the screen is gone. One cleanup ends them all, and a request
/// answered or ended sooner leaves nothing behind.
#[derive(Clone, Copy)]
pub struct Tasks(leptos::prelude::StoredValue<std::sync::Arc<std::sync::Mutex<Running>>>);

/// The requests under way, each by the number it was given.
#[derive(Default)]
pub struct Running {
    given: u64,
    under_way: Vec<(u64, futures_util::future::AbortHandle)>,
}

impl Running {
    fn end(running: &std::sync::Mutex<Self>) {
        let mut held = running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, under_way) in held.under_way.drain(..) {
            under_way.abort();
        }
    }
}

impl Tasks {
    /// The tasks of the owner running now.
    pub fn here() -> Self {
        use leptos::prelude::{StoredValue, on_cleanup};
        let running = std::sync::Arc::new(std::sync::Mutex::new(Running::default()));
        let ended = running.clone();
        on_cleanup(move || Running::end(&ended));
        Self(StoredValue::new(running))
    }

    /// End every task under way under it, as its owner's cleanup does.
    pub fn end(self) {
        use leptos::prelude::WithValue as _;
        self.0.try_with_value(|running| Running::end(running));
    }

    /// Run `task` under it, while its owner stands: what it returns ends it sooner.
    pub fn spawn(
        self,
        task: impl Future<Output = ()> + 'static,
    ) -> futures_util::future::AbortHandle {
        use futures_util::future::{AbortHandle, Abortable};
        use leptos::prelude::GetValue as _;
        let (abort, registration) = AbortHandle::new_pair();
        let Some(running) = self.0.try_get_value() else {
            abort.abort();
            return abort;
        };
        let given = {
            let mut held = running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held.given += 1;
            let given = held.given;
            held.under_way.push((given, abort.clone()));
            given
        };
        leptos::task::spawn_local(async move {
            let _ = Abortable::new(task, registration).await;
            let mut held = running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held.under_way.retain(|(held, _)| *held != given);
        });
        abort
    }
}
