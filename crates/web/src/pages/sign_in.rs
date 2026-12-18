//! The sign-in screen: the sign-in card in the middle of the page, signing in by the
//! methods the server offers, single sign-on, a password, or both, where with single
//! sign-on alone its button is the main action and nothing is sent while a field is empty
//! or a sign-in is under way; and the way to the docs, read signed out.

use leptos::prelude::*;
use skyhook_display::accounts::AccountRecord;

use crate::{
    api::{self, Failure, Methods},
    components::{Button, CenterFrame, Field, FieldNote, IconName, SignInCard, Size, Variant},
    page,
};

/// Why single sign-on sent the browser back without signing it in, by the kind of refusal
/// the server named.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SignInRefusal {
    Flow,
    Denied,
    Provider,
    Unverified,
    Unnamed,
    NameTaken,
    Other,
}

impl SignInRefusal {
    pub fn of(kind: &str) -> Self {
        match kind {
            "oidc_flow" => Self::Flow,
            "oidc_denied" => Self::Denied,
            "oidc_provider" => Self::Provider,
            "oidc_unverified" => Self::Unverified,
            "oidc_unnamed" => Self::Unnamed,
            "name_taken" => Self::NameTaken,
            _ => Self::Other,
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Flow => "That sign-in was not begun in this browser, or took too long.",
            Self::Denied => "The identity provider did not sign you in.",
            Self::Provider => "The identity provider could not be reached.",
            Self::Unverified => "The identity provider's answer did not verify.",
            Self::Unnamed => "The identity provider gave no name an account can have.",
            Self::NameTaken => "Another account has the name the identity provider gave.",
            Self::Other => "Single sign-on did not sign you in.",
        }
    }
}

#[component]
pub fn SignIn(
    methods: Methods,
    refused: Option<SignInRefusal>,
    /// Told the account once the browser is signed in by a password.
    signed_in: Callback<AccountRecord>,
) -> impl IntoView {
    let refusal = RwSignal::new(None::<String>);
    let pending = RwSignal::new(false);
    let tasks = page::Tasks::here();
    let password = move |(name, password): (String, String)| {
        pending.set(true);
        tasks.spawn(async move {
            let answer = api::sign_in(&name, &password).await;
            pending.set(false);
            match answer {
                Ok(account) => signed_in.run(account),
                Err(Failure::Refused(_)) => {
                    refusal.set(Some("Wrong name or password.".to_owned()));
                }
                Err(unreached) => refusal.set(Some(unreached.said())),
            }
        });
    };
    let name = RwSignal::new(String::new());
    let secret = RwSignal::new(String::new());
    let ready = move || !pending.get() && !name.get().is_empty() && !secret.get().is_empty();
    let sso = methods.oidc().then(|| {
        let variant = match methods {
            Methods::Oidc => Variant::Primary,
            _ => Variant::Secondary,
        };
        view! {
            <div class="sign-in-card-sso">
                <Button label="Single sign-on" variant=variant size=Size::Touch wide=true on_press=|()| page::leave_for("sign-in/oidc")/>
                {refused.map(|refused| view! { <FieldNote text=refused.words() error=true/> })}
            </div>
        }
    });
    let divider = (methods == Methods::PasswordAndOidc).then(|| {
        view! {
            <div role="separator" class="divider">
                <span aria-hidden="true" class="divider-line"></span>
                <span class="divider-label">"or"</span>
                <span aria-hidden="true" class="divider-line"></span>
            </div>
        }
    });
    let fields = methods.password().then(|| {
        view! {
            <Field
                id="sign-in-name"
                label="Account name"
                value=name
                autocomplete="username"
                size=Size::Touch
                on_change=move |next| name.set(next)
            />
            <Field
                id="sign-in-password"
                label="Password"
                input_type="password"
                value=secret
                autocomplete="current-password"
                size=Size::Touch
                error=refusal
                on_change=move |next| secret.set(next)
            />
            <Button
                label="Sign in"
                variant=Variant::Primary
                size=Size::Touch
                wide=true
                submit=true
                disabled=Signal::derive(move || !ready())
                on_press=move |()| {
                    if untrack(ready) {
                        password((name.get_untracked(), secret.get_untracked()));
                    }
                }
            />
        }
    });
    view! {
        <CenterFrame>
            <SignInCard>
                {sso}{divider}{fields}
                <div class="sign-in-card-docs">
                    <Button label="Docs" variant=Variant::Text size=Size::Toolbar icon=IconName::Docs href=Some(Signal::stored("docs".to_owned()))/>
                </div>
            </SignInCard>
        </CenterFrame>
    }
}
