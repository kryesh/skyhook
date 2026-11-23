//! What a deployment sets: the environment variables the server reads, once, as it starts.

use std::{
    ffi::OsString,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
};

use skyhook_link::{InvalidServerUrl, ServerUrl};
use url::Url;

use crate::{
    account::{AccountName, InvalidAccountName, PasswordHash},
    oidc::{AdminRole, InvalidIssuer, InvalidScope, OidcSettings},
};

/// An environment variable the server reads. One set to nothing counts as unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variable {
    DataDir,
    ShimsDir,
    DaemonsDir,
    HttpIp,
    HttpPort,
    PublicUrl,
    AdminName,
    AdminPassword,
    SeedConfig,
    OidcIssuer,
    OidcClientId,
    OidcClientSecret,
    OidcRoleScope,
    OidcRoleClaim,
    OidcAdminRole,
}

impl Variable {
    pub const fn name(self) -> &'static str {
        match self {
            Self::DataDir => "SKYHOOK_DATA_DIR",
            Self::ShimsDir => "SKYHOOK_SHIMS_DIR",
            Self::DaemonsDir => "SKYHOOK_DAEMONS_DIR",
            Self::HttpIp => "SKYHOOK_HTTP_IP",
            Self::HttpPort => "SKYHOOK_HTTP_PORT",
            Self::PublicUrl => "SKYHOOK_PUBLIC_URL",
            Self::AdminName => "SKYHOOK_ADMIN_NAME",
            Self::AdminPassword => "SKYHOOK_ADMIN_PASSWORD",
            Self::SeedConfig => "SKYHOOK_SEED_CONFIG",
            Self::OidcIssuer => "SKYHOOK_OIDC_ISSUER",
            Self::OidcClientId => "SKYHOOK_OIDC_CLIENT_ID",
            Self::OidcClientSecret => "SKYHOOK_OIDC_CLIENT_SECRET",
            Self::OidcRoleScope => "SKYHOOK_OIDC_ROLE_SCOPE",
            Self::OidcRoleClaim => "SKYHOOK_OIDC_ROLE_CLAIM",
            Self::OidcAdminRole => "SKYHOOK_OIDC_ADMIN_ROLE",
        }
    }

    /// Its value as `read` reads the environment, unless it is set to nothing.
    fn read(self, read: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
        read(self.name()).filter(|value| !value.is_empty())
    }

    fn text(self, value: OsString) -> Result<String, SettingsError> {
        value
            .into_string()
            .map_err(|_| SettingsError::NotText(self))
    }
}

impl fmt::Display for Variable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Why the environment does not make a deployment's settings. It never shows a value.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("{0} must be set")]
    Unset(Variable),
    #[error("{0} must be text")]
    NotText(Variable),
    #[error("{0} must be an IP address")]
    Ip(Variable),
    #[error("{0} must be a port number")]
    Port(Variable),
    #[error("{0} names no server: {1}")]
    Url(Variable, InvalidServerUrl),
    #[error("{0}: {1}")]
    Name(Variable, InvalidAccountName),
    #[error("{0} must be an Argon2id hash, as `skyhook-server --hash-password` prints one")]
    PasswordHash(Variable),
    #[error("{0}: {1}")]
    Issuer(Variable, InvalidIssuer),
    #[error("{0}: {1}")]
    Scope(Variable, InvalidScope),
    #[error(
        "{set} is set without {unset}: OIDC sign-in needs the issuer, the client id and the \
         client secret"
    )]
    Incomplete { set: Variable, unset: Variable },
}

/// The URL its users and its peers reach the server at, through whatever terminates TLS
/// in front of it. The server cannot learn it from the plain HTTP it is handed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicUrl {
    server: ServerUrl,
    origin: String,
    https: bool,
}

impl std::str::FromStr for PublicUrl {
    type Err = InvalidServerUrl;

    fn from_str(text: &str) -> Result<Self, InvalidServerUrl> {
        let server: ServerUrl = text.parse()?;
        let url = Url::parse(server.as_str()).expect("a server's URL is a URL");
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            https: url.scheme() == "https",
            server,
        })
    }
}

impl PublicUrl {
    /// The server as its peers name it: each proves itself to this URL.
    pub fn server(&self) -> &ServerUrl {
        &self.server
    }

    /// Its origin as a browser writes it in an `Origin` header: the scheme, the host and
    /// any port that is not the scheme's own.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The URL of the server's own `path`, which starts with `/`.
    pub fn at(&self, path: &str) -> String {
        format!("{}{path}", self.server.as_str().trim_end_matches('/'))
    }

    pub fn is_https(&self) -> bool {
        self.https
    }

    /// Whether browsers and peers reach the server unencrypted across a network: by
    /// `http` to a host that is not this machine.
    pub fn is_plain(&self) -> bool {
        let url = Url::parse(self.server.as_str()).expect("a server's URL is a URL");
        !self.https && !crate::oidc::loopback(&url)
    }
}

/// The admin a new data directory is first given, with the hash of its password.
#[derive(Clone, Debug)]
pub struct FirstAdmin {
    pub name: AccountName,
    pub password: PasswordHash,
}

impl FirstAdmin {
    /// The admin `SKYHOOK_ADMIN_NAME` and `SKYHOOK_ADMIN_PASSWORD` name as `read` reads
    /// the environment, if both are set; neither is read without the other.
    pub(crate) fn from_environment(
        read: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Option<Self>, SettingsError> {
        use Variable::{AdminName, AdminPassword};
        let (Some(name), Some(password)) = (AdminName.read(&read), AdminPassword.read(&read))
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            name: (AdminName.text(name)?.parse())
                .map_err(|error| SettingsError::Name(AdminName, error))?,
            password: (password.to_str().and_then(|hash| hash.parse().ok()))
                .ok_or(SettingsError::PasswordHash(AdminPassword))?,
        }))
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Where the server keeps everything it stores.
    pub data_dir: PathBuf,
    /// Where the shims the targets of sessions on machines are bootstrapped with are,
    /// each named `<os>-<arch>`.
    pub shims_dir: Option<PathBuf>,
    /// Where the daemon binaries the server hands out are, each named `<os>-<arch>`.
    pub daemons_dir: Option<PathBuf>,
    /// The address its one plain-HTTP port listens at.
    pub listen: SocketAddr,
    pub public_url: PublicUrl,
    /// The `config.yaml` the system's configuration is first set from.
    pub seed_config: Option<PathBuf>,
    /// The provider browsers sign in with, if any.
    pub oidc: Option<OidcSettings>,
}

impl Settings {
    /// The address a server listens at unless told otherwise: reachable from its own
    /// machine alone, so one started bare is not exposed.
    pub const DEFAULT_IP: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    pub const DEFAULT_PORT: u16 = 8080;
    /// The ID token claim that carries roles unless told otherwise.
    pub const DEFAULT_ROLE_CLAIM: &str = "groups";

    pub fn from_environment(
        read: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, SettingsError> {
        use Variable::{
            DaemonsDir, DataDir, HttpIp, HttpPort, OidcAdminRole, OidcClientId, OidcClientSecret,
            OidcIssuer, OidcRoleClaim, OidcRoleScope, PublicUrl, SeedConfig, ShimsDir,
        };
        let set = |variable: Variable| variable.read(&read);
        let text = |variable: Variable| set(variable).map(|value| variable.text(value)).transpose();
        let required = |variable| text(variable)?.ok_or(SettingsError::Unset(variable));
        let ip = (text(HttpIp)?.map(|ip| ip.parse()).transpose())
            .map_err(|_| SettingsError::Ip(HttpIp))?;
        let port = (text(HttpPort)?.map(|port| port.parse()).transpose())
            .map_err(|_| SettingsError::Port(HttpPort))?;
        let oidc = match (
            text(OidcIssuer)?,
            text(OidcClientId)?,
            text(OidcClientSecret)?,
            text(OidcRoleScope)?,
            text(OidcRoleClaim)?,
            text(OidcAdminRole)?,
        ) {
            (Some(issuer), Some(client_id), Some(secret), scope, claim, admin) => {
                Some(OidcSettings {
                    issuer: (issuer.parse())
                        .map_err(|error| SettingsError::Issuer(OidcIssuer, error))?,
                    client_id,
                    client_secret: secret.into(),
                    admin_role: admin.map(|role| AdminRole {
                        claim: claim.unwrap_or_else(|| Self::DEFAULT_ROLE_CLAIM.to_owned()),
                        role,
                    }),
                    role_scope: (scope.map(|scope| scope.parse()).transpose())
                        .map_err(|error| SettingsError::Scope(OidcRoleScope, error))?,
                })
            }
            (None, None, None, None, None, None) => None,
            (issuer, client_id, secret, scope, claim, admin) => {
                let given = [
                    (OidcIssuer, issuer.is_some()),
                    (OidcClientId, client_id.is_some()),
                    (OidcClientSecret, secret.is_some()),
                    (OidcRoleScope, scope.is_some()),
                    (OidcRoleClaim, claim.is_some()),
                    (OidcAdminRole, admin.is_some()),
                ];
                let first = |set: bool| {
                    let found = given.iter().find(|(_, given)| *given == set);
                    found.expect("some are set and some are not").0
                };
                return Err(SettingsError::Incomplete {
                    set: first(true),
                    unset: first(false),
                });
            }
        };
        Ok(Self {
            data_dir: set(DataDir).ok_or(SettingsError::Unset(DataDir))?.into(),
            shims_dir: set(ShimsDir).map(PathBuf::from),
            daemons_dir: set(DaemonsDir).map(PathBuf::from),
            listen: SocketAddr::new(
                ip.unwrap_or(Self::DEFAULT_IP),
                port.unwrap_or(Self::DEFAULT_PORT),
            ),
            public_url: (required(PublicUrl)?.parse())
                .map_err(|error| SettingsError::Url(PublicUrl, error))?,
            seed_config: set(SeedConfig).map(PathBuf::from),
            oidc,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(variables: &[(&str, &str)]) -> Result<Settings, SettingsError> {
        Settings::from_environment(|name| {
            let value = variables.iter().find(|(variable, _)| *variable == name);
            value.map(|(_, value)| value.into())
        })
    }

    /// A bare deployment listens on loopback, each variable replaces its default, and
    /// what cannot be read is refused by the variable's name.
    #[test]
    fn the_environment_makes_settings_or_names_the_variable_at_fault() {
        const BARE: [(&str, &str); 2] = [
            ("SKYHOOK_DATA_DIR", "/data"),
            ("SKYHOOK_PUBLIC_URL", "http://127.0.0.1:8080"),
        ];
        let bare = parse(&BARE).unwrap();
        assert_eq!(bare.data_dir, PathBuf::from("/data"));
        assert_eq!(bare.listen, "127.0.0.1:8080".parse().unwrap());
        assert!(bare.daemons_dir.is_none() && bare.shims_dir.is_none());
        assert_eq!(bare.public_url.origin(), "http://127.0.0.1:8080");
        assert!(!bare.public_url.is_https() && !bare.public_url.is_plain());

        let with = |more: &[(&'static str, &'static str)]| {
            // A later value of a variable stands in for the bare one.
            let variables: Vec<_> = more.iter().chain(&BARE).copied().collect();
            parse(&variables)
        };
        let deployed = with(&[
            ("SKYHOOK_HTTP_IP", "::"),
            ("SKYHOOK_HTTP_PORT", "9000"),
            ("SKYHOOK_PUBLIC_URL", "HTTPS://Skyhook.Example:443/hosted/"),
            ("SKYHOOK_DAEMONS_DIR", "/daemons"),
            ("SKYHOOK_SHIMS_DIR", "/shims"),
            ("SKYHOOK_SEED_CONFIG", "/seed/config.yaml"),
        ])
        .unwrap();
        assert_eq!(deployed.listen, "[::]:9000".parse().unwrap());
        assert_eq!(deployed.daemons_dir, Some(PathBuf::from("/daemons")));
        assert_eq!(deployed.shims_dir, Some(PathBuf::from("/shims")));
        let seed = deployed.seed_config.as_deref();
        assert_eq!(seed, Some(std::path::Path::new("/seed/config.yaml")));
        let server = deployed.public_url.server();
        assert_eq!(server.as_str(), "https://skyhook.example/hosted");
        assert_eq!(deployed.public_url.origin(), "https://skyhook.example");
        assert!(deployed.public_url.is_https() && !deployed.public_url.is_plain());
        let plain = with(&[("SKYHOOK_PUBLIC_URL", "http://skyhook.example")]);
        assert!(plain.unwrap().public_url.is_plain());

        use Variable::{DataDir, HttpIp, HttpPort, PublicUrl};
        assert_eq!(
            parse(&BARE[1..]).unwrap_err(),
            SettingsError::Unset(DataDir)
        );
        assert_eq!(
            parse(&BARE[..1]).unwrap_err(),
            SettingsError::Unset(PublicUrl)
        );
        for (variable, value, refused) in [
            ("SKYHOOK_HTTP_IP", "localhost", SettingsError::Ip(HttpIp)),
            ("SKYHOOK_HTTP_PORT", "65536", SettingsError::Port(HttpPort)),
            (
                "SKYHOOK_PUBLIC_URL",
                "wss://skyhook.example",
                SettingsError::Url(PublicUrl, InvalidServerUrl::Scheme),
            ),
            (
                "SKYHOOK_PUBLIC_URL",
                "https://admin@skyhook.example",
                SettingsError::Url(PublicUrl, InvalidServerUrl::Parts),
            ),
        ] {
            assert_eq!(with(&[(variable, value)]).unwrap_err(), refused);
        }
        // Set to nothing is unset.
        assert!(with(&[("SKYHOOK_HTTP_PORT", "")]).is_ok());
    }

    /// OIDC sign-in takes its issuer, client id and secret together, and has its issuer
    /// reached over TLS unless it is on this machine. Roles follow the provider only with
    /// an admin role, by the `groups` claim unless another is named. A role scope is asked
    /// for beside `openid email profile` whenever one is named, once. No refusal shows the
    /// value refused.
    #[test]
    fn oidc_takes_its_issuer_client_and_secret_together() {
        use Variable::{
            OidcAdminRole, OidcClientId, OidcClientSecret, OidcIssuer, OidcRoleClaim, OidcRoleScope,
        };
        const OIDC: [(&str, &str); 5] = [
            ("SKYHOOK_DATA_DIR", "/data"),
            ("SKYHOOK_PUBLIC_URL", "https://skyhook.example"),
            ("SKYHOOK_OIDC_ISSUER", "https://id.example/realms/corp"),
            ("SKYHOOK_OIDC_CLIENT_ID", "skyhook"),
            ("SKYHOOK_OIDC_CLIENT_SECRET", "hunter42"),
        ];
        let with = |more: &[(&'static str, &'static str)]| {
            let variables: Vec<_> = more.iter().chain(&OIDC).copied().collect();
            parse(&variables)
        };
        let oidc = with(&[]).unwrap().oidc.unwrap();
        assert_eq!(oidc.issuer.as_str(), "https://id.example/realms/corp");
        assert!(oidc.admin_role.is_none());
        assert_eq!(oidc.scope(), "openid email profile");
        let admin_role = |more: &[_]| with(more).unwrap().oidc.unwrap().admin_role;
        let role = |claim: &str| {
            let (claim, role) = (claim.to_owned(), "admins".to_owned());
            Some(AdminRole { claim, role })
        };
        const ADMIN_ROLE: (&str, &str) = ("SKYHOOK_OIDC_ADMIN_ROLE", "admins");
        const ROLE_CLAIM: (&str, &str) = ("SKYHOOK_OIDC_ROLE_CLAIM", "roles");
        assert_eq!(admin_role(&[ADMIN_ROLE]), role("groups"));
        assert_eq!(admin_role(&[ADMIN_ROLE, ROLE_CLAIM]), role("roles"));
        assert_eq!(admin_role(&[ROLE_CLAIM]), None);
        const ROLE_SCOPE: (&str, &str) = ("SKYHOOK_OIDC_ROLE_SCOPE", "groups");
        let scope = |more: &[_]| with(more).unwrap().oidc.unwrap().scope();
        assert_eq!(scope(&[ROLE_SCOPE]), "openid email profile groups");
        assert_eq!(
            scope(&[("SKYHOOK_OIDC_ROLE_SCOPE", "email")]),
            "openid email profile"
        );
        let local = with(&[("SKYHOOK_OIDC_ISSUER", "http://127.0.0.1:9000")]);
        assert!(local.unwrap().oidc.is_some());

        let incomplete = |set, unset| SettingsError::Incomplete { set, unset };
        for (unset, value) in [
            ("SKYHOOK_OIDC_ISSUER", incomplete(OidcClientId, OidcIssuer)),
            (
                "SKYHOOK_OIDC_CLIENT_ID",
                incomplete(OidcIssuer, OidcClientId),
            ),
            (
                "SKYHOOK_OIDC_CLIENT_SECRET",
                incomplete(OidcIssuer, OidcClientSecret),
            ),
        ] {
            assert_eq!(with(&[(unset, "")]).unwrap_err(), value);
        }
        for (alone, set) in [
            (ROLE_SCOPE, OidcRoleScope),
            (ROLE_CLAIM, OidcRoleClaim),
            (ADMIN_ROLE, OidcAdminRole),
        ] {
            let refused = parse(&[OIDC[0], OIDC[1], alone]).unwrap_err();
            assert_eq!(refused, incomplete(set, OidcIssuer));
        }
        for value in [
            "http://id.example",
            "https://id.example/?realm=corp",
            "https://hunter42@id.example",
        ] {
            let refused = with(&[("SKYHOOK_OIDC_ISSUER", value)]).unwrap_err();
            assert!(matches!(refused, SettingsError::Issuer(OidcIssuer, _)));
            assert!(!refused.to_string().contains("hunter42"), "{refused}");
        }
        for value in [
            "hunter42 groups",
            "\"hunter42\"",
            "hunter42\\",
            "hunter42\u{e9}",
        ] {
            let refused = with(&[("SKYHOOK_OIDC_ROLE_SCOPE", value)]).unwrap_err();
            assert_eq!(refused, SettingsError::Scope(OidcRoleScope, InvalidScope));
            assert!(!refused.to_string().contains("hunter42"), "{refused}");
        }
    }
}
