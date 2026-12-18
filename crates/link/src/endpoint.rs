//! Where a connection goes and what it is for: what its two ends must agree on before
//! the server admits it.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use url::Url;

/// A server's URL, as its peers are configured with it:
/// `http` or `https`, a host, and optionally a port and a path the server is deployed
/// under. Two spellings of one URL, such as with and without a trailing slash, are
/// equal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerUrl(Url);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidServerUrl {
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error("must be an http or https URL")]
    Scheme,
    #[error("must not carry credentials, a query or a fragment")]
    Parts,
}

impl FromStr for ServerUrl {
    type Err = InvalidServerUrl;

    fn from_str(text: &str) -> Result<Self, InvalidServerUrl> {
        let mut url = Url::parse(text)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(InvalidServerUrl::Scheme);
        }
        let credentials = !url.username().is_empty() || url.password().is_some();
        if credentials || url.query().is_some() || url.fragment().is_some() {
            return Err(InvalidServerUrl::Parts);
        }
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
        Ok(Self(url))
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl ServerUrl {
    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// The host, as the URL writes it, and the port a connection to the server is made
    /// to.
    pub(crate) fn address(&self) -> (&str, u16) {
        let host = self.0.host_str().expect("an http URL names a host");
        let port = self.0.port_or_known_default();
        (host, port.expect("an http URL has a port"))
    }

    pub(crate) fn endpoint(&self, purpose: Purpose) -> Url {
        let mut url = self.0.clone();
        let scheme = match url.scheme() {
            "https" => "wss",
            _ => "ws",
        };
        url.set_scheme(scheme)
            .expect("an http URL is a WebSocket URL of the other scheme");
        let path = format!("{}{}", url.path().trim_end_matches('/'), purpose.path());
        url.set_path(&path);
        url
    }
}

/// What a peer is to its server, which decides who may enrol it and what the server
/// opens streams on it for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, skyhook_base::enums::NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A machine's daemon.
    Machine,
    /// A command line tethered to the server.
    Client,
}

/// What a connection is for. Each purpose has its own endpoint, and a proof made for
/// one is refused at another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The connection a peer keeps, on which the server asks it for streams.
    Control(Role),
    /// One stream the server asked for.
    Stream,
    /// A client's view of its account's sessions, which carries the display protocol.
    Display,
}

impl Purpose {
    pub const fn path(self) -> &'static str {
        match self {
            Self::Control(Role::Machine) => "/link/machine",
            Self::Control(Role::Client) => "/link/client",
            Self::Stream => "/link/stream",
            Self::Display => "/link/display",
        }
    }

    /// The purpose as a proof's signed bytes name it.
    pub(crate) const fn tag(self) -> u8 {
        match self {
            Self::Control(Role::Machine) => 1,
            Self::Control(Role::Client) => 2,
            Self::Stream => 3,
            Self::Display => 4,
        }
    }
}

/// The versions a connection's two ends must share: this crate's own
/// [`VERSION`](crate::VERSION), and that of the protocol the connection carries, or
/// for a control connection the streams it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Version {
    pub link: u32,
    pub protocol: u32,
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.link, self.protocol)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Endpoint<'a> {
    pub server: &'a ServerUrl,
    pub purpose: Purpose,
    /// The version of the protocol the endpoint's connections carry.
    pub protocol: u32,
}

impl Endpoint<'_> {
    pub fn version(&self) -> Version {
        Version {
            link: crate::VERSION,
            protocol: self.protocol,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server is named by its scheme, host, port and path alone, however the URL is
    /// spelled, and its endpoints are WebSocket URLs under that path.
    #[test]
    fn a_server_url_is_one_server_however_it_is_spelled() {
        let parse = |text: &str| text.parse::<ServerUrl>();
        let server = parse("https://skyhook.example/hosted").unwrap();
        for spelling in [
            "https://skyhook.example/hosted/",
            "HTTPS://Skyhook.Example:443/hosted",
        ] {
            assert_eq!(parse(spelling).unwrap(), server, "{spelling}");
        }
        assert_eq!(
            server.endpoint(Purpose::Stream).as_str(),
            "wss://skyhook.example/hosted/link/stream"
        );
        let plain = parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(
            plain.endpoint(Purpose::Control(Role::Machine)).as_str(),
            "ws://127.0.0.1:8080/link/machine"
        );
        for (text, problem) in [
            ("wss://skyhook.example", InvalidServerUrl::Scheme),
            ("https://user@skyhook.example", InvalidServerUrl::Parts),
            ("https://skyhook.example/?a=b", InvalidServerUrl::Parts),
        ] {
            assert_eq!(parse(text).unwrap_err(), problem, "{text}");
        }
        assert!(matches!(parse("skyhook"), Err(InvalidServerUrl::Url(_))));
    }
}
