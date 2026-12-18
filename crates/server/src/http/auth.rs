//! Whom a request acts as: the sign-in its bearer token or its cookie names, each level
//! of authorization an extractor, and the one rule about where a cookie's request may
//! come from.

use axum::{
    extract::{FromRequestParts, OptionalFromRequestParts},
    http::{
        HeaderMap,
        header::{AUTHORIZATION, COOKIE, ORIGIN},
        request::Parts,
    },
};
use chrono::Utc;

use super::App;
use crate::Error;
use crate::{
    account::{Caller, Denied, Leave},
    oidc,
    settings::PublicUrl,
    token::Token,
};

/// A cookie the server hands browsers, each holding a token. Its scripts never read one.
#[derive(Clone, Copy, Debug)]
pub(super) enum Cookie<'a> {
    SignIn,
    /// The secret of the sign-in by OIDC in progress whose state it holds, one cookie
    /// for each, so sign-ins begun in several tabs go on side by side. The provider
    /// sends the browser back by a navigation from its own site, which a browser sends
    /// no `SameSite=Strict` cookie with, so this one is `Lax`: it is sent with a
    /// navigation from anywhere, and makes nothing of a request but that.
    Flow(&'a str),
}

/// The seconds a browser is asked to keep a sign-in: as long as browsers keep any. The
/// store, not the browser, decides when a sign-in has ended.
const KEPT: u64 = 400 * 24 * 60 * 60;

impl Cookie<'_> {
    /// Its name. Where browsers reach the server over TLS it has the `__Host-` prefix,
    /// by which they refuse a cookie of that name from any other host, or one set
    /// without `Secure`.
    fn name(self, url: &PublicUrl) -> String {
        let host = match url.is_https() {
            true => "__Host-",
            false => "",
        };
        match self {
            Self::SignIn => format!("{host}skyhook_sign_in"),
            Self::Flow(state) => format!("{host}skyhook_oidc_flow_{state}"),
        }
    }

    /// The `Set-Cookie` that hands a browser `token` in this cookie, or without one
    /// takes the cookie away.
    pub(super) fn set(self, url: &PublicUrl, token: Option<&Token>) -> String {
        let (lasts, same_site) = match self {
            Self::SignIn => (KEPT, "Strict"),
            Self::Flow(_) => (oidc::LIFETIME.as_secs(), "Lax"),
        };
        let (token, kept) = match token {
            Some(token) => (token.reveal(), lasts),
            None => (String::new(), 0),
        };
        let name = self.name(url);
        let secure = match url.is_https() {
            true => "; Secure",
            false => "",
        };
        format!("{name}={token}; Path=/; Max-Age={kept}; HttpOnly; SameSite={same_site}{secure}")
    }

    pub(super) fn of<'a>(self, headers: &'a HeaderMap, url: &PublicUrl) -> Option<&'a str> {
        let name = self.name(url);
        let mut cookies = (headers.get_all(COOKIE).iter())
            .filter_map(|header| header.to_str().ok())
            .flat_map(|header| header.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='));
        let (_, token) = cookies.find(|(cookie, _)| **cookie == name)?;
        Some(token)
    }
}

/// What a request signed in by cookie asks only from the configured public origin,
/// where one is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnOrigin {
    /// A change: any method that is not safe, every one but `GET`, `HEAD`, `OPTIONS`
    /// and `TRACE`.
    Change,
    /// A display connection.
    Display,
}

impl std::fmt::Display for OwnOrigin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Change => "a request that changes something and signs in by cookie",
            Self::Display => "a display connection that signs in by cookie",
        })
    }
}

enum Presented {
    Bearer(Token),
    Cookie(Token),
}

impl Presented {
    /// The token of an `Authorization: Bearer` header, which counts alone when there is
    /// such a header, and otherwise the cookie's. An `Authorization` of another scheme
    /// is whatever stands in front of the server's to read, not the server's.
    fn of(headers: &HeaderMap, url: &PublicUrl) -> Option<Self> {
        // Each header's scheme and what follows it, which may be nothing or no text.
        let schemes = headers.get_all(AUTHORIZATION).iter().map(|header| {
            let header = header.as_bytes();
            let scheme = header.iter().position(|byte| *byte == b' ');
            header.split_at(scheme.unwrap_or(header.len()))
        });
        let mut bearers = schemes.filter(|(scheme, _)| scheme.eq_ignore_ascii_case(b"bearer"));
        if let Some((_, token)) = bearers.next() {
            let token = std::str::from_utf8(token).ok();
            return token
                .and_then(|token| Token::parse(token.trim()))
                .map(Self::Bearer);
        }
        Token::parse(Cookie::SignIn.of(headers, url)?).map(Self::Cookie)
    }

    /// A browser can send its cookie on another page's request, so a change by cookie
    /// is subject to the deployment's origin check. A bearer token is sent only by a
    /// client that means to send it.
    fn admitted(parts: &Parts, app: &App) -> Result<Option<Self>, Error> {
        let asked = (!parts.method.is_safe()).then_some(OwnOrigin::Change);
        Self::admitted_for(parts, app, asked)
    }

    /// [`admitted`](Self::admitted), including a WebSocket upgrade.
    fn admitted_for(
        parts: &Parts,
        app: &App,
        asked: Option<OwnOrigin>,
    ) -> Result<Option<Self>, Error> {
        let Some(presented) = Self::of(&parts.headers, &app.public_url) else {
            return Ok(None);
        };
        if let (Self::Cookie(_), Some(asked)) = (&presented, asked)
            && let Some(required) = app.public_url.required_origin()
            && parts.headers.get(ORIGIN).map(|origin| origin.as_bytes())
                != Some(required.as_bytes())
        {
            return Err(Error::CrossOrigin(asked));
        }
        Ok(Some(presented))
    }

    fn token(&self) -> &Token {
        let (Self::Bearer(token) | Self::Cookie(token)) = self;
        token
    }
}

async fn signed_in(app: &App, token: &Token) -> Result<Option<Caller>, Error> {
    let caller = app.accounts.authenticate(token, Utc::now()).await?;
    if let Some(caller) = &caller {
        tracing::Span::current().record("account", caller.account.name.as_str());
    }
    Ok(caller)
}

/// The caller of a request that may be made with what it presents, if that is a sign-in
/// that stands.
async fn caller(parts: &Parts, app: &App) -> Result<Option<Caller>, Error> {
    match Presented::admitted(parts, app)? {
        Some(presented) => signed_in(app, presented.token()).await,
        None => Ok(None),
    }
}

/// Whom a request to switch its connection to a display connection acts as. Such a
/// connection changes things for as long as it lasts, though its request is a `GET`,
/// so it gets the same origin check as a change by cookie.
pub(super) async fn upgrading(parts: &Parts, app: &App) -> Result<Caller, Error> {
    let presented = Presented::admitted_for(parts, app, Some(OwnOrigin::Display))?;
    let presented = presented.ok_or(Denied::SignedOut)?;
    let caller = signed_in(app, presented.token()).await?;
    Ok(caller.ok_or(Denied::SignedOut)?)
}

/// The holder of a sign-in that has not ended.
pub(super) struct SignedIn(pub(super) Caller);

/// A signed-in admin's leave to ask.
pub(super) struct Admin(pub(super) Leave);

/// A sign-in, a current bearer enrolment token or a machine signing the download.
pub(super) struct Downloads;

impl FromRequestParts<App> for SignedIn {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        Ok(Self(caller(parts, app).await?.ok_or(Denied::SignedOut)?))
    }
}

/// A request that presents no sign-in, or one that has ended, is a stranger's.
impl OptionalFromRequestParts<App> for SignedIn {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Option<Self>, Error> {
        Ok(caller(parts, app).await?.map(Self))
    }
}

impl FromRequestParts<App> for Admin {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let signed_in = <SignedIn as FromRequestParts<App>>::from_request_parts(parts, app);
        let SignedIn(caller) = signed_in.await?;
        Ok(Self(caller.admin()?))
    }
}

impl FromRequestParts<App> for Downloads {
    type Rejection = Error;

    /// A bearer is looked up as a sign-in's token and then as an enrolment token, each
    /// by its hash, so a token that is neither is looked up the same way whatever it was
    /// meant to be, and is refused as signed out either way.
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let proof = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        if let Some(key) =
            proof.and_then(|value| skyhook_link::download::signer(value, parts.uri.path()))
        {
            return match app.links.enrolled_machine(key).await? {
                true => Ok(Self),
                false => Err(Denied::SignedOut.into()),
            };
        }
        let presented = Presented::admitted(parts, app)?.ok_or(Denied::SignedOut)?;
        if signed_in(app, presented.token()).await?.is_some() {
            return Ok(Self);
        }
        match presented {
            Presented::Bearer(token) if app.links.enrols_machines(&token).await? => Ok(Self),
            Presented::Bearer(_) | Presented::Cookie(_) => Err(Denied::SignedOut.into()),
        }
    }
}
