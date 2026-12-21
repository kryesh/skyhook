//! The client's routes, and the gate every route passes through: the sign-in screen until
//! the browser is signed in, then the connection and the signed-in frame with the route's
//! screen in it. The docs are read signed out too, in a frame of their own with the way to
//! sign in.

use leptos::prelude::*;
use leptos_router::{
    components::{ParentRoute, Route, Routes},
    hooks::use_location,
    path,
};
use skyhook_display::accounts::{AccountRecord, Role};

use crate::{
    api::{self, Methods},
    components::Screen,
    connection::{self, Ended, Page},
    docs::Place,
    live::Link,
    page,
    pages::{
        docs::{DocsView, PublicDocs},
        new_chat, new_session, session, sessions, settings,
        shell::{Shell, Signed},
        sign_in::{SignIn, SignInRefusal},
        workspaces::ManageWorkspaces,
    },
};

#[component]
pub fn App() -> impl IntoView {
    crate::theme::apply();
    if let Some(kind) = page::take_sign_in_refusal() {
        provide_context(SignInRefusal::of(&kind));
    }
    view! {
        <Screen>
            <page::BrowserRouter>
                <Routes fallback=|| ()>
                    <ParentRoute path=path!("") view=Gate>
                        <Route path=path!("") view=|| page::redirect("sessions")/>
                        <Route path=path!("sessions") view=sessions::Sessions/>
                        <Route path=path!("sessions/new") view=new_session::NewSession/>
                        <Route path=path!("sessions/:id") view=session::Session/>
                        <Route path=path!("chats") view=sessions::Chats/>
                        <Route path=path!("chats/new") view=new_chat::NewChat/>
                        <Route path=path!("chats/:id") view=session::Session/>
                        <Route path=path!("workspaces/*path") view=ManageWorkspaces/>
                        <ParentRoute path=path!("settings") view=settings::Settings>
                            <Route path=path!("") view=|| page::redirect("settings/machines")/>
                            <Route path=path!("machines/*host") view=settings::Machines/>
                            <Route path=path!("providers") view=settings::Providers/>
                            <Route path=path!("delegations") view=settings::Delegations/>
                            <Route path=path!("mcp") view=settings::McpServers/>
                            <Route path=path!("modes") view=settings::Modes/>
                            <Route path=path!("defaults") view=settings::Defaults/>
                            <Route path=path!("skills") view=settings::Skills/>
                            <Route path=path!("account") view=settings::account::Account/>
                        </ParentRoute>
                        // One view for every page of the docs, kept as the page shown changes.
                        <Route path=path!("docs/*page") view=|| view! { <DocsView place=Place::Client/> }/>
                        <Route path=path!("*any") view=|| ()/>
                    </ParentRoute>
                </Routes>
            </page::BrowserRouter>
        </Screen>
    }
}

/// What the gate shows.
#[derive(Clone)]
enum Phase {
    /// Asking the server whether this browser is signed in.
    Asking,
    SignIn(Methods, Option<SignInRefusal>),
    Signed(AccountRecord),
}

/// The gate before every screen: the signed-in frame holding the route's screen,
/// or sign-in and the public docs.
#[component]
fn Gate() -> impl IntoView {
    let phase = RwSignal::new(Phase::Asking);
    let page = Page::new();
    let refused = use_context::<SignInRefusal>();
    let base = page::base().pathname();
    let location = use_location();
    let docs = Memo::new(move |_| {
        (location.pathname).with(|path| Place::Client.route(path, &base).is_some())
    });
    let tasks = page::Tasks::here();
    tasks.spawn(async move {
        let mut pause = page::Pause::new();
        loop {
            // Where the docs are read, a browser holding no sign-in is asked nothing it is
            // refused.
            let asked = match docs.get_untracked() {
                true => match api::server().await {
                    Ok(about) if about.held.is_none() => {
                        return phase.set(Phase::SignIn(about.sign_in, refused));
                    }
                    Ok(_) => api::account().await,
                    Err(failure) => Err(failure),
                },
                false => api::account().await,
            };
            match asked {
                Ok(account) => return phase.set(Phase::Signed(account)),
                Err(api::Failure::Refused(_)) => return sign_in(phase, refused).await,
                Err(api::Failure::Unreached) => pause.wait().await,
            }
        }
    });
    let signed_in = Callback::new(move |account| phase.set(Phase::Signed(account)));
    move || match phase.get() {
        Phase::Asking => ().into_any(),
        Phase::SignIn(..) if docs.get() => {
            view! { <PublicDocs sign_in="sessions"><DocsView place=Place::Client/></PublicDocs> }
                .into_any()
        }
        Phase::SignIn(methods, refused) => view! { <SignIn methods refused signed_in/> }.into_any(),
        Phase::Signed(account) => signed_in_frame(phase, page, account).into_any(),
    }
}

/// Show the sign-in screen with the methods the server offers, asking until it answers.
async fn sign_in(phase: RwSignal<Phase>, refused: Option<SignInRefusal>) {
    let mut pause = page::Pause::new();
    loop {
        if let Ok(about) = api::server().await {
            return phase.set(Phase::SignIn(about.sign_in, refused));
        }
        pause.wait().await;
    }
}

/// The link belongs to this frame alone. Never publish a new account's
/// connection to the old frame, even while its cleanup is pending.
fn signed_in_frame(phase: RwSignal<Phase>, page: Page, account: AccountRecord) -> impl IntoView {
    let link = Link(RwSignal::new_local(None));
    let admin = RwSignal::new(account.role == Role::Admin);
    let nickname = RwSignal::new(account.nickname.clone());
    let signed = Signed {
        name: account.name.clone(),
        created: account.created,
        nickname: nickname.read_only(),
        admin: admin.read_only(),
    };
    let edits = page::Edits::default();
    provide_context(edits);
    let outdated = RwSignal::new(false);
    page::Tasks::here().spawn(async move {
        let refresh = move |current: AccountRecord| {
            admin.set(current.role == Role::Admin);
            nickname.set(current.nickname);
        };
        match connection::hold(page, account, refresh, move |sessions| link.0.set(sessions)).await {
            Ended::SignedOut => sign_in(phase, None).await,
            Ended::Changed(current) => phase.set(Phase::Signed(current)),
            Ended::OutOfDate => {
                if edits.any() || !page::reload() {
                    outdated.set(true);
                }
            }
        }
    });
    view! { <Shell link signed outdated=outdated.read_only()/> }
}
