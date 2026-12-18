//! Stable daemon downloads for signed-in callers, machines being enrolled and
//! enrolled machines, including those too far out of date to connect.

use axum::{
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, ETAG, IF_NONE_MATCH, VARY},
    },
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use skyhook_base::host::Platform;

use super::{App, api::Named, auth::Downloads};
use crate::Error;

/// The platform a daemon binary is built for, as its name writes it: `<os>-<arch>`.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Built(Platform);

#[derive(Debug, thiserror::Error)]
#[error("a daemon is named by the platform it is built for, as <os>-<arch>")]
pub(super) struct NoPlatform;

impl TryFrom<String> for Built {
    type Error = NoPlatform;

    fn try_from(name: String) -> Result<Self, NoPlatform> {
        Platform::parse(&name).map(Self).ok_or(NoPlatform)
    }
}

pub(super) async fn daemon(
    State(app): State<App>,
    _: Downloads,
    Named(Built(platform)): Named<Built>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let daemon = app.daemons.get(platform).ok_or(Error::NoDaemon(platform))?;
    let etag = daemon.etag.as_str();
    let gzip = daemon.gzip && super::accepts_encoding(&headers, "gzip");
    // The digest identifies the executable, not a particular gzip encoding of it.
    let weak = gzip.then(|| format!("W/{etag}"));
    let validators = [
        (ETAG, weak.as_deref().unwrap_or(etag)),
        (CACHE_CONTROL, "private, no-cache"),
        (VARY, "Accept-Encoding"),
    ];
    let mut conditions = headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|field| field.to_str().ok());
    if conditions.any(|value| {
        value.trim() == "*"
            || value
                .split(',')
                .map(str::trim)
                .any(|tag| tag.strip_prefix("W/").unwrap_or(tag) == etag)
    }) {
        return Ok((StatusCode::NOT_MODIFIED, validators).into_response());
    }
    let saved = format!("skyhook-daemon{}", platform.os.executable_suffix());
    let attachment = [(
        CONTENT_DISPOSITION,
        format!("attachment; filename=\"{saved}\""),
    )];
    let encoding = gzip.then_some([(CONTENT_ENCODING, "gzip")]);
    let body = if gzip {
        daemon.bytes.clone()
    } else {
        daemon.plain().await?
    };
    Ok((validators, attachment, encoding, body).into_response())
}
