//! The daemon binaries the server hands out to a signed-in caller or to the holder of
//! an enrolment token, so that a machine being set up takes the daemon of the server's
//! version from the server it will connect to.

use std::io;

use axum::{
    body::Body,
    extract::State,
    http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use skyhook_worker::target::Platform;
use tokio::fs::File;
use tokio_util::io::ReaderStream;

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
) -> Result<Response, Error> {
    let directory = app.daemons.as_ref().ok_or(Error::NoDaemons)?;
    // The file is named as the platform spells itself, never by the request's text.
    let path = directory.join(platform.to_string());
    let opened = async {
        let file = File::open(path).await?;
        let length = file.metadata().await?;
        io::Result::Ok((file, length))
    };
    let (file, length) = match opened.await {
        Ok((file, metadata)) if metadata.is_file() => (file, metadata.len()),
        Ok(_) => return Err(Error::NoDaemon(platform)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::NoDaemon(platform));
        }
        Err(error) => return Err(Error::Daemon(platform, error)),
    };
    let saved = format!("skyhook-daemon{}", platform.os.executable_suffix());
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_owned()),
        (CONTENT_LENGTH, length.to_string()),
        (
            CONTENT_DISPOSITION,
            format!("attachment; filename=\"{saved}\""),
        ),
    ];
    Ok((headers, Body::from_stream(ReaderStream::new(file))).into_response())
}
