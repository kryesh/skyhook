//! What a deployment sets: the environment variables the server reads, once, as it starts.

use std::{
    ffi::OsString,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
};

use skyhook_link::{InvalidServerUrl, ServerUrl};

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
    SignIn,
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
            Self::SignIn => "SKYHOOK_SIGN_IN",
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
    #[error("{0} must be `oidc` or unset")]
    SignIn(Variable),
    #[error(
        "{} is `oidc`, but OIDC sign-in is not configured: set {}, {} and {}",
        Variable::SignIn,
        Variable::OidcIssuer,
        Variable::OidcClientId,
        Variable::OidcClientSecret
    )]
    OidcOnlyUnconfigured,
    #[error(
        "{} is `oidc`, under which no password signs in: unset {}",
        Variable::SignIn,
        Variable::AdminPassword
    )]
    OidcOnlyAdminPassword,
}

/// The address for links and redirects. Only an explicitly configured URL binds
/// peer proofs and cookie requests to a single address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicUrl {
    server: ServerUrl,
    required_origin: Option<String>,
}

impl std::str::FromStr for PublicUrl {
    type Err = InvalidServerUrl;

    fn from_str(text: &str) -> Result<Self, InvalidServerUrl> {
        let server: ServerUrl = text.parse()?;
        let origin = server.as_url().origin().ascii_serialization();
        Ok(Self {
            server,
            required_origin: Some(origin),
        })
    }
}

impl PublicUrl {
    fn listening(listen: SocketAddr) -> Self {
        let server = format!("http://{listen}")
            .parse()
            .expect("an HTTP socket address is a server URL");
        Self {
            server,
            required_origin: None,
        }
    }

    /// The configured URL or, by default, the HTTP listener.
    pub fn server(&self) -> &ServerUrl {
        &self.server
    }

    /// A wildcard listener says nothing about how a peer can reach it.
    pub(crate) fn advertised(&self) -> Option<&ServerUrl> {
        let wildcard = match self.server.as_url().host() {
            Some(url::Host::Ipv4(ip)) => ip.is_unspecified(),
            Some(url::Host::Ipv6(ip)) => ip.is_unspecified(),
            _ => false,
        };
        self.required_server()
            .or_else(|| (!wildcard).then_some(&self.server))
    }

    /// The URL a peer must sign, if the deployment requires one.
    pub fn required_server(&self) -> Option<&ServerUrl> {
        self.required_origin.as_ref().map(|_| &self.server)
    }

    /// The origin required of cookie requests, as a browser writes it.
    pub fn required_origin(&self) -> Option<&str> {
        self.required_origin.as_deref()
    }

    /// The URL of the server's own `path`, which starts with `/`.
    pub fn at(&self, path: &str) -> String {
        format!("{}{path}", self.server.as_str().trim_end_matches('/'))
    }

    /// The path the server is published under as a page's base: `/`, or the URL's path
    /// and `/`.
    pub fn base(&self) -> String {
        format!("{}/", self.server.as_url().path().trim_end_matches('/'))
    }

    pub fn is_https(&self) -> bool {
        self.server.as_url().scheme() == "https"
    }

    /// Whether browsers and peers reach the server unencrypted across a network: by
    /// `http` to a host that is not this machine.
    pub fn is_plain(&self) -> bool {
        !self.is_https() && !crate::oidc::loopback(self.server.as_url())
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

/// How account holders sign in.
#[derive(Clone, Debug)]
pub enum SignInMethods {
    /// By local password, and through the OIDC provider as well where one is configured.
    Passwords(Option<OidcSettings>),
    /// Through the OIDC provider alone: no password signs in, is set or is checked, and
    /// no local account is made.
    Oidc(OidcSettings),
}

impl SignInMethods {
    pub fn into_oidc(self) -> Option<OidcSettings> {
        match self {
            Self::Passwords(oidc) => oidc,
            Self::Oidc(oidc) => Some(oidc),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Where the server keeps everything it stores.
    pub data_dir: PathBuf,
    /// Where the shims the targets of sessions on machines are bootstrapped with are,
    /// each named `<os>-<arch>`.
    pub shims_dir: Option<PathBuf>,
    /// Where the daemon binaries the server hands out are, named `<os>-<arch>` or `<os>-<arch>.gz`.
    pub daemons_dir: Option<PathBuf>,
    /// The address its one plain-HTTP port listens at.
    pub listen: SocketAddr,
    pub public_url: PublicUrl,
    /// The `config.yaml` the system's configuration is first set from.
    pub seed_config: Option<PathBuf>,
    pub sign_in: SignInMethods,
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
            AdminPassword, DaemonsDir, DataDir, HttpIp, HttpPort, OidcAdminRole, OidcClientId,
            OidcClientSecret, OidcIssuer, OidcRoleClaim, OidcRoleScope, PublicUrl, SeedConfig,
            ShimsDir, SignIn,
        };
        let set = |variable: Variable| variable.read(&read);
        let text = |variable: Variable| set(variable).map(|value| variable.text(value)).transpose();
        let ip = (text(HttpIp)?.map(|ip| ip.parse()).transpose())
            .map_err(|_| SettingsError::Ip(HttpIp))?;
        let port = (text(HttpPort)?.map(|port| port.parse()).transpose())
            .map_err(|_| SettingsError::Port(HttpPort))?;
        let listen = SocketAddr::new(
            ip.unwrap_or(Self::DEFAULT_IP),
            port.unwrap_or(Self::DEFAULT_PORT),
        );
        let public_url = match text(PublicUrl)? {
            Some(url) => url
                .parse()
                .map_err(|error| SettingsError::Url(PublicUrl, error))?,
            None => self::PublicUrl::listening(listen),
        };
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
        let sign_in = match (text(SignIn)?.as_deref(), oidc) {
            (None, oidc) => SignInMethods::Passwords(oidc),
            (Some("oidc"), None) => return Err(SettingsError::OidcOnlyUnconfigured),
            (Some("oidc"), Some(_)) if set(AdminPassword).is_some() => {
                return Err(SettingsError::OidcOnlyAdminPassword);
            }
            (Some("oidc"), Some(oidc)) => SignInMethods::Oidc(oidc),
            (Some(_), _) => return Err(SettingsError::SignIn(SignIn)),
        };
        Ok(Self {
            data_dir: set(DataDir).ok_or(SettingsError::Unset(DataDir))?.into(),
            shims_dir: set(ShimsDir).map(PathBuf::from),
            daemons_dir: set(DaemonsDir).map(PathBuf::from),
            listen,
            public_url,
            seed_config: set(SeedConfig).map(PathBuf::from),
            sign_in,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: (&str, &str) = ("SKYHOOK_DATA_DIR", "/data");

    fn parse(variables: &[(&str, &str)]) -> Result<Settings, SettingsError> {
        Settings::from_environment(|name| {
            let value = variables.iter().find(|(variable, _)| *variable == name);
            value.map(|(_, value)| value.into())
        })
    }

    /// The public URL follows the HTTP listener unless set separately. A bare deployment
    /// listens on loopback, and what cannot be read is refused by the variable's name.
    #[test]
    fn the_environment_makes_settings_or_names_the_variable_at_fault() {
        let bare = parse(&[DATA]).unwrap();
        assert_eq!(bare.data_dir, PathBuf::from("/data"));
        assert_eq!(bare.listen, "127.0.0.1:8080".parse().unwrap());
        assert!(bare.daemons_dir.is_none() && bare.shims_dir.is_none());
        assert_eq!(bare.public_url.server().as_str(), "http://127.0.0.1:8080/");
        assert!(!bare.public_url.is_https() && !bare.public_url.is_plain());

        let direct = parse(&[
            DATA,
            ("SKYHOOK_HTTP_IP", "::1"),
            ("SKYHOOK_HTTP_PORT", "9000"),
            ("SKYHOOK_PUBLIC_URL", ""),
        ])
        .unwrap();
        assert_eq!(
            direct.public_url.advertised().unwrap().as_str(),
            "http://[::1]:9000/"
        );
        for ip in ["0.0.0.0", "::"] {
            let any = parse(&[DATA, ("SKYHOOK_HTTP_IP", ip)]).unwrap();
            assert!(any.public_url.advertised().is_none());
        }

        let deployed = parse(&[
            DATA,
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
        assert_eq!(
            deployed.public_url.required_origin(),
            Some("https://skyhook.example")
        );
        assert!(deployed.public_url.is_https() && !deployed.public_url.is_plain());
        let plain = parse(&[DATA, ("SKYHOOK_PUBLIC_URL", "http://skyhook.example")]);
        assert!(plain.unwrap().public_url.is_plain());

        use Variable::{DataDir, HttpIp, HttpPort, PublicUrl};
        assert_eq!(parse(&[]).unwrap_err(), SettingsError::Unset(DataDir));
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
            assert_eq!(parse(&[DATA, (variable, value)]).unwrap_err(), refused);
        }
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
        const OIDC: [(&str, &str); 4] = [
            DATA,
            ("SKYHOOK_OIDC_ISSUER", "https://id.example/realms/corp"),
            ("SKYHOOK_OIDC_CLIENT_ID", "skyhook"),
            ("SKYHOOK_OIDC_CLIENT_SECRET", "hunter42"),
        ];
        let with = |more: &[(&'static str, &'static str)]| {
            let variables: Vec<_> = more.iter().chain(&OIDC).copied().collect();
            parse(&variables)
        };
        let oidc = with(&[]).unwrap().sign_in.into_oidc().unwrap();
        assert_eq!(oidc.issuer.as_str(), "https://id.example/realms/corp");
        assert!(oidc.admin_role.is_none());
        assert_eq!(oidc.scope(), "openid email profile");
        let admin_role = |more: &[_]| with(more).unwrap().sign_in.into_oidc().unwrap().admin_role;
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
        let scope = |more: &[_]| with(more).unwrap().sign_in.into_oidc().unwrap().scope();
        assert_eq!(scope(&[ROLE_SCOPE]), "openid email profile groups");
        assert_eq!(
            scope(&[("SKYHOOK_OIDC_ROLE_SCOPE", "email")]),
            "openid email profile"
        );
        let local = with(&[("SKYHOOK_OIDC_ISSUER", "http://127.0.0.1:9000")]);
        assert!(local.unwrap().sign_in.into_oidc().is_some());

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
            let refused = parse(&[DATA, alone]).unwrap_err();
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

    /// Signing in by OIDC alone takes an OIDC provider and no first admin's password, and
    /// `SKYHOOK_SIGN_IN` takes no other value. Unset, passwords sign in, beside OIDC
    /// where it is configured.
    #[test]
    fn oidc_only_sign_in_needs_oidc_and_no_first_admin_password() {
        const OIDC: [(&str, &str); 3] = [
            ("SKYHOOK_OIDC_ISSUER", "https://id.example"),
            ("SKYHOOK_OIDC_CLIENT_ID", "skyhook"),
            ("SKYHOOK_OIDC_CLIENT_SECRET", "hunter42"),
        ];
        const ONLY: (&str, &str) = ("SKYHOOK_SIGN_IN", "oidc");
        const PASSWORD: (&str, &str) = ("SKYHOOK_ADMIN_PASSWORD", "$argon2id$v=19$m=8,t=1,p=1$");
        let with = |more: &[&[(&'static str, &'static str)]]| {
            let variables = more.iter().copied().flatten().chain([&DATA]);
            parse(&variables.copied().collect::<Vec<_>>())
        };
        let only = with(&[&OIDC, &[ONLY]]).unwrap().sign_in;
        assert!(matches!(only, SignInMethods::Oidc(_)), "{only:?}");
        let beside = with(&[&OIDC, &[PASSWORD]]).unwrap().sign_in;
        assert!(
            matches!(beside, SignInMethods::Passwords(Some(_))),
            "{beside:?}"
        );
        let bare = with(&[]).unwrap().sign_in;
        assert!(matches!(bare, SignInMethods::Passwords(None)), "{bare:?}");

        let unconfigured = with(&[&[ONLY]]).unwrap_err();
        assert_eq!(unconfigured, SettingsError::OidcOnlyUnconfigured);
        let password = with(&[&OIDC, &[ONLY, PASSWORD]]).unwrap_err();
        assert_eq!(password, SettingsError::OidcOnlyAdminPassword);
        for value in ["OIDC", "password", "oidc "] {
            let refused = with(&[&OIDC, &[("SKYHOOK_SIGN_IN", value)]]).unwrap_err();
            assert_eq!(refused, SettingsError::SignIn(Variable::SignIn), "{value}");
        }
    }
}
