//! Whom a request acts as: the sign-in its bearer token or its cookie names, each level
//! of authorization an extractor, and the one rule about where a cookie's request may
//! come from.

use axum::{
    extract::FromRequestParts,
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

/// What a request that presents the sign-in cookie asks only from the server's own
/// pages.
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

    /// What `parts` present, when the request may be made with it. A browser sends its
    /// cookie along with whatever page makes it ask, so a request that changes something
    /// has to show that the server's own pages made it. A bearer token is sent only by a
    /// client that means to send it.
    fn admitted(parts: &Parts, app: &App) -> Result<Self, Error> {
        let asked = (!parts.method.is_safe()).then_some(OwnOrigin::Change);
        Self::admitted_for(parts, app, asked)
    }

    /// [`admitted`](Self::admitted), for a request that asks `asked`, if it asks
    /// anything only the server's own pages may ask with the cookie.
    fn admitted_for(parts: &Parts, app: &App, asked: Option<OwnOrigin>) -> Result<Self, Error> {
        let presented = Self::of(&parts.headers, &app.public_url).ok_or(Denied::SignedOut)?;
        if let (Self::Cookie(_), Some(asked)) = (&presented, asked) {
            let origin = parts.headers.get(ORIGIN).map(|origin| origin.as_bytes());
            if origin != Some(app.public_url.origin().as_bytes()) {
                return Err(Error::CrossOrigin(asked));
            }
        }
        Ok(presented)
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

/// Whom a request to switch its connection to a display connection acts as. Such a
/// connection changes things for as long as it lasts, though its request is a `GET`,
/// and a browser opens one from whatever page it is on, cookie and all: one that
/// presents the cookie must come from the server's own pages.
pub(super) async fn upgrading(parts: &Parts, app: &App) -> Result<Caller, Error> {
    let presented = Presented::admitted_for(parts, app, Some(OwnOrigin::Display))?;
    let caller = signed_in(app, presented.token()).await?;
    Ok(caller.ok_or(Denied::SignedOut)?)
}

/// The holder of a sign-in that has not ended.
pub(super) struct SignedIn(pub(super) Caller);

/// A signed-in admin's leave to ask.
pub(super) struct Admin(pub(super) Leave);

/// Whoever may take a daemon: the holder of a sign-in, or a machine being set up, which
/// has the enrolment token it enrols with, the system's or an account's, to present as
/// its bearer and nothing else. A download changes nothing, so a cookie's request for
/// one may come from any origin.
pub(super) struct Downloads;

impl FromRequestParts<App> for SignedIn {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let presented = Presented::admitted(parts, app)?;
        let caller = signed_in(app, presented.token()).await?;
        Ok(Self(caller.ok_or(Denied::SignedOut)?))
    }
}

impl FromRequestParts<App> for Admin {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let SignedIn(caller) = SignedIn::from_request_parts(parts, app).await?;
        Ok(Self(caller.admin()?))
    }
}

impl FromRequestParts<App> for Downloads {
    type Rejection = Error;

    /// A bearer is looked up as a sign-in's token and then as an enrolment token, each
    /// by its hash, so a token that is neither is looked up the same way whatever it was
    /// meant to be, and is refused as signed out either way.
    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let presented = Presented::admitted(parts, app)?;
        if signed_in(app, presented.token()).await?.is_some() {
            return Ok(Self);
        }
        match presented {
            Presented::Bearer(token) if app.links.enrols_machines(&token).await? => Ok(Self),
            Presented::Bearer(_) | Presented::Cookie(_) => Err(Denied::SignedOut.into()),
        }
    }
}
