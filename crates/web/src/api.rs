//! The server's HTTP API as the page asks it: requests to the page's own origin, under its
//! base, which the sign-in cookie goes with.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use skyhook_base::decode::{Layer, Segment, Shape};
use skyhook_base::host::Platform;
use skyhook_config::target::MachineName;
use skyhook_display::accounts::{AccountRecord, Role};
use skyhook_display::config::Revision;
use skyhook_display::config::row::{Name, Named, Row};
use skyhook_display::identity::SessionId;
use skyhook_display::{HostId, MachineId};
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, Request, RequestCredentials, RequestInit, Response};

use crate::entries::{self, Changing, Owner, Written};
use crate::hosts::Changed;
use skyhook_display::accounts::AccountName;

/// Why a request did not answer what it asked.
pub enum Failure {
    /// The server refused it.
    Refused(Refusal),
    /// No answer arrived that the page could read.
    Unreached,
}

impl Failure {
    /// Whether the server refused it because what it named of what it saves over changed
    /// since it was read.
    pub fn stale(&self) -> bool {
        matches!(self, Self::Refused(refusal) if refusal.error == Kind::Stale)
    }

    /// What a person is told of it: the server's own words of a refusal.
    pub fn said(self) -> String {
        match self {
            Self::Refused(refusal) => refusal.message,
            Self::Unreached => "The server did not answer.".to_owned(),
        }
    }
}

/// The kinds of refusal the page tells apart.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    SignedOut,
    NoSignIn,
    /// What a change named of what it saves over changed since it was read.
    Stale,
    #[serde(other)]
    Other,
}

/// A refusal as the server answers it: its kind, what it says of it, and, of a change to
/// the configuration, what it refuses of each setting.
#[derive(Deserialize)]
pub struct Refusal {
    pub error: Kind,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// What a refusal says of one setting: the row it is of, where it is of one, and the
/// setting's path from the document's root.
#[derive(Deserialize)]
pub struct Diagnostic {
    machine: Option<MachineName>,
    section: Option<Name>,
    name: Option<Name>,
    key: Option<Name>,
    #[serde(default)]
    path: Vec<Segment>,
    message: String,
}

impl From<Diagnostic> for entries::Diagnostic {
    fn from(diagnostic: Diagnostic) -> Self {
        let Diagnostic {
            machine,
            section,
            name,
            key,
            path,
            message,
        } = diagnostic;
        Self {
            row: spelled(machine, section, name, key),
            path,
            message,
        }
    }
}

/// How the server signs browsers in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(from = "Offered")]
pub enum Methods {
    Password,
    PasswordAndOidc,
    Oidc,
}

impl Methods {
    pub fn password(self) -> bool {
        self != Self::Oidc
    }

    pub fn oidc(self) -> bool {
        self != Self::Password
    }
}

#[derive(Deserialize)]
struct Offered {
    oidc: bool,
    password: bool,
}

impl From<Offered> for Methods {
    fn from(offered: Offered) -> Self {
        match (offered.oidc, offered.password) {
            (true, false) => Methods::Oidc,
            (true, true) => Methods::PasswordAndOidc,
            (false, _) => Methods::Password,
        }
    }
}

/// The account this browser is signed in to.
pub async fn account() -> Result<AccountRecord, Failure> {
    request("GET", "api/v1/account", None).await
}

/// What the server tells of itself: to anyone, how it signs browsers in; to the holder of a
/// sign-in, what it tells that holder alone besides.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Server {
    pub sign_in: Methods,
    #[serde(flatten)]
    pub held: Option<Held>,
}

/// What the server tells the holder of a sign-in alone: the address machines name it by, the
/// platforms it has a daemon for, and, to an admin, whether each single sign-on sets its
/// account's role.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Held {
    public_url: Option<String>,
    pub daemons: Vec<Platform>,
    #[serde(default)]
    pub roles_follow_oidc: bool,
}

impl Held {
    /// With only a wildcard listener, use the URL this browser reached.
    pub fn daemon_server(&self) -> String {
        self.public_url
            .clone()
            .unwrap_or_else(|| crate::page::base().href())
    }
}

/// What the server tells this browser of itself; asked of one that may hold no sign-in,
/// it is never refused.
pub async fn server() -> Result<Server, Failure> {
    request("GET", "api/v1/server", None).await
}

#[derive(Deserialize)]
struct Token {
    token: String,
}

/// The token that enrols a machine of this account's own.
pub async fn enrolment_token() -> Result<String, Failure> {
    let Token { token } = request("GET", "api/v1/account/enrolment-token", None).await?;
    Ok(token)
}

/// Replace this account's enrolment token: the one it held enrols nothing more.
pub async fn rotate_enrolment_token() -> Result<String, Failure> {
    let Token { token } = request("POST", "api/v1/account/enrolment-token", None).await?;
    Ok(token)
}

/// Delete one of this account's sessions.
pub async fn delete_session(session: SessionId) -> Result<(), Failure> {
    let path = format!("api/v1/sessions/{session}");
    send("DELETE", &path, None).await.map(|_| ())
}

#[derive(Serialize)]
struct Credentials<'a> {
    name: &'a str,
    password: &'a str,
}

#[derive(Deserialize)]
struct SignedIn {
    account: AccountRecord,
}

/// Sign in to `name` by `password`; the browser keeps the cookie the server sets.
pub async fn sign_in(name: &str, password: &str) -> Result<AccountRecord, Failure> {
    let body = serde_json::to_string(&Credentials { name, password });
    let body = body.map_err(|_| Failure::Unreached)?;
    let SignedIn { account } = request("POST", "api/v1/sign-in", Some(body)).await?;
    Ok(account)
}

/// End this browser's sign-in, and the connection it holds.
pub async fn sign_out() -> Result<(), Failure> {
    send("POST", "api/v1/sign-out", None).await.map(|_| ())
}

/// A sign-in to the caller's account: when it began and was last used, and whether it is
/// the one asking.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct SignIn {
    pub id: i64,
    pub created: DateTime<Utc>,
    pub used: DateTime<Utc>,
    pub current: bool,
}

/// The sign-ins to the caller's account.
pub async fn sign_ins() -> Result<Vec<SignIn>, Failure> {
    request("GET", "api/v1/sign-ins", None).await
}

/// End the sign-in `id` to the caller's account.
pub async fn end_sign_in(id: i64) -> Result<(), Failure> {
    let path = format!("api/v1/sign-ins/{id}");
    send("DELETE", &path, None).await.map(|_| ())
}

#[derive(Serialize)]
struct NewAccount<'a> {
    name: &'a str,
    role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
}

/// Create a local account, with a password where one is given.
pub async fn create_account(name: &str, role: Role, password: Option<&str>) -> Result<(), Failure> {
    let body = serde_json::to_string(&NewAccount {
        name,
        role,
        password,
    });
    let body = body.map_err(|_| Failure::Unreached)?;
    send("POST", "api/v1/accounts", Some(body))
        .await
        .map(|_| ())
}

/// Delete the account `name`, with everything the server keeps of it.
pub async fn delete_account(name: &str) -> Result<(), Failure> {
    let path = format!("api/v1/accounts/{}", segment(name)?);
    send("DELETE", &path, None).await.map(|_| ())
}

#[derive(Serialize)]
struct NewRole {
    role: Role,
}

/// Give the account `name` the role `role`.
pub async fn set_role(name: &str, role: Role) -> Result<(), Failure> {
    let body = serde_json::to_string(&NewRole { role }).map_err(|_| Failure::Unreached)?;
    let path = format!("api/v1/accounts/{}/role", segment(name)?);
    send("PUT", &path, Some(body)).await.map(|_| ())
}

#[derive(Serialize)]
struct NewPassword<'a> {
    password: &'a str,
}

/// Make `password` the password of the local account `name`.
pub async fn set_password(name: &str, password: &str) -> Result<(), Failure> {
    let body = serde_json::to_string(&NewPassword { password });
    let body = body.map_err(|_| Failure::Unreached)?;
    let path = format!("api/v1/accounts/{}/password", segment(name)?);
    send("PUT", &path, Some(body)).await.map(|_| ())
}

/// The path a layer is named by in the configuration's routes.
fn layer(layer: Layer) -> &'static str {
    match layer {
        Layer::System => "system",
        Layer::User => "user",
    }
}

#[derive(Deserialize)]
struct Schema {
    shape: Shape,
}

/// Where the API keeps `document`, under `kind` of path: the shared configuration, or a
/// product's settings.
fn document(kind: &str, document: &Named) -> String {
    match document {
        Named::Config => format!("api/v1/{kind}config"),
        Named::Product(product) => format!("api/v1/{kind}products/{product}"),
    }
}

/// What `layer` may write of `named`, as the caller would write it.
pub async fn schema(named: &Named, of: Layer) -> Result<Shape, Failure> {
    let path = format!("{}/{}", document("schema/", named), layer(of));
    let Schema { shape } = request("GET", &path, None).await?;
    Ok(shape)
}

/// The row a refusal names by its parts.
fn spelled(
    machine: Option<MachineName>,
    section: Option<Name>,
    name: Option<Name>,
    key: Option<Name>,
) -> Option<Row> {
    match (section, name, key) {
        (Some(section), Some(name), None) => Some(Row::Entry {
            machine,
            section,
            name,
        }),
        (None, None, Some(key)) => Some(Row::Value { machine, key }),
        _ => None,
    }
}

/// Make `changes` to `layer`'s rows of `named`, in order, all or none, each only where its
/// row is as it expects: answers each row written, at the revision it is left at.
pub async fn change(
    named: &Named,
    of: Layer,
    changes: &[Changing],
) -> Result<Vec<Written>, Failure> {
    let body = serde_json::to_string(changes).map_err(|_| Failure::Unreached)?;
    let path = format!("{}/{}/changes", document("", named), layer(of));
    request("POST", &path, Some(body)).await
}

#[derive(Serialize)]
struct Body<'a> {
    body: &'a str,
}

/// Make `body` the instruction text every agent of `layer` is given; none where it is
/// empty.
pub async fn set_instructions(of: Layer, body: &str) -> Result<(), Failure> {
    let path = format!("api/v1/instructions/{}", layer(of));
    if body.trim().is_empty() {
        return send("DELETE", &path, None).await.map(|_| ());
    }
    let body = serde_json::to_string(&Body { body }).map_err(|_| Failure::Unreached)?;
    send("PUT", &path, Some(body)).await.map(|_| ())
}

/// The token that enrols a system machine, which an admin reads.
pub async fn machines_enrolment_token() -> Result<String, Failure> {
    let Token { token } = request("GET", "api/v1/machines/enrolment-token", None).await?;
    Ok(token)
}

/// Replace the token that enrols a system machine: the one it was enrols nothing more.
pub async fn rotate_machines_enrolment_token() -> Result<String, Failure> {
    let Token { token } = request("POST", "api/v1/machines/enrolment-token", None).await?;
    Ok(token)
}

/// Give the machine `machine` the settings `settings` changes.
pub async fn set_machine(machine: MachineId, settings: &Changed) -> Result<(), Failure> {
    let body = serde_json::to_string(settings).map_err(|_| Failure::Unreached)?;
    let path = format!("api/v1/machines/{}", machine.0);
    send("PATCH", &path, Some(body)).await.map(|_| ())
}

/// Grant the system machine `machine` to the account `account`, or, where `granted` is
/// false, withdraw that grant.
pub async fn grant_machine(
    machine: MachineId,
    account: &AccountName,
    granted: bool,
) -> Result<(), Failure> {
    let path = format!(
        "api/v1/machines/{}/grants/{}",
        machine.0,
        segment(account.as_str())?
    );
    let method = if granted { "PUT" } else { "DELETE" };
    send(method, &path, None).await.map(|_| ())
}

/// The path of a machine's or a tethered client's routes.
fn host(host: HostId) -> String {
    match host {
        HostId::Machine(machine) => format!("api/v1/machines/{}", machine.0),
        HostId::Client(client) => format!("api/v1/clients/{}", client.0),
    }
}

/// Revoke `host`: it is refused from then on.
pub async fn revoke(of: HostId) -> Result<(), Failure> {
    send("POST", &format!("{}/revoke", host(of)), None)
        .await
        .map(|_| ())
}

/// Delete `host`, a revoked one.
pub async fn delete_host(of: HostId) -> Result<(), Failure> {
    send("DELETE", &host(of), None).await.map(|_| ())
}

async fn request<T: DeserializeOwned>(
    method: &str,
    path: &str,
    body: Option<String>,
) -> Result<T, Failure> {
    let text = send(method, path, body).await?;
    serde_json::from_str(&text).map_err(|_| Failure::Unreached)
}

/// Ask `path` by `method`, sending `body` as JSON: the answer's text.
async fn send(method: &str, path: &str, body: Option<String>) -> Result<String, Failure> {
    let body = body.map(|body| ("application/json", body));
    let response = exchange(method, path, body, &[]).await?;
    let text = JsFuture::from(response.text().map_err(|_| Failure::Unreached)?).await;
    Ok(text
        .map_err(|_| Failure::Unreached)?
        .as_string()
        .unwrap_or_default())
}

/// Ask `path` by `method`, sending `body` as its kind of content and `headers`: the answer,
/// where it is not a refusal.
async fn exchange(
    method: &str,
    path: &str,
    body: Option<(&str, String)>,
    headers: &[(&str, String)],
) -> Result<Response, Failure> {
    let unreached = |_| Failure::Unreached;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_credentials(RequestCredentials::SameOrigin);
    let sent = Headers::new().map_err(unreached)?;
    for (name, value) in headers {
        sent.set(name, value).map_err(unreached)?;
    }
    if let Some((kind, body)) = body {
        sent.set("Content-Type", kind).map_err(unreached)?;
        init.set_body(&JsValue::from_str(&body));
    }
    init.set_headers(&sent);
    let request = Request::new_with_str_and_init(path, &init).map_err(unreached)?;
    let window = web_sys::window().ok_or(Failure::Unreached)?;
    let response = JsFuture::from(window.fetch_with_request(&request)).await;
    let response: Response = response.map_err(unreached)?.unchecked_into();
    if response.ok() {
        return Ok(response);
    }
    let text = JsFuture::from(response.text().map_err(unreached)?).await;
    let text = text.map_err(unreached)?.as_string().unwrap_or_default();
    let refusal = serde_json::from_str(&text).map_err(|_| Failure::Unreached)?;
    Err(Failure::Refused(refusal))
}

/// `name` as one segment of a request's path, where it may be one: the browser reads a
/// segment `.` or `..` as a step through the path, so such a name addresses another route,
/// and is sent nowhere.
fn segment(name: &str) -> Result<String, Failure> {
    match name {
        "" | "." | ".." => Err(Failure::Unreached),
        name => Ok(js_sys::encode_uri_component(name).into()),
    }
}

/// The path of a skill directory of `owner`'s, or of a file or folder `path` within it: of
/// another account's, as an admin reads it.
fn skill_path(owner: &Owner, skill: &str, path: &str) -> Result<String, Failure> {
    let skills = match owner {
        Owner::Account(account) => format!("api/v1/accounts/{}/skills", segment(account.as_str())?),
        Owner::Shared => format!("api/v1/skills/{}", layer(Layer::System)),
        Owner::You => format!("api/v1/skills/{}", layer(Layer::User)),
    };
    let mut at = format!("{skills}/{}", segment(skill)?);
    for name in path.split('/').filter(|name| !name.is_empty()) {
        at.push('/');
        at.push_str(&segment(name)?);
    }
    Ok(at)
}

/// Where a skill's file is downloaded from.
pub fn skill_file_href(of: &Owner, skill: &str, path: &str) -> Option<String> {
    skill_path(of, skill, path).ok()
}

/// The bytes of `owner`'s skill `skill`'s file `path`, and the revision they are at.
pub async fn skill_file(
    of: &Owner,
    skill: &str,
    path: &str,
) -> Result<(Vec<u8>, Revision), Failure> {
    let response = exchange("GET", &skill_path(of, skill, path)?, None, &[]).await?;
    let revision = etag(&response).ok_or(Failure::Unreached)?;
    let unreached = |_| Failure::Unreached;
    let bytes = JsFuture::from(response.array_buffer().map_err(unreached)?).await;
    let bytes = js_sys::Uint8Array::new(&bytes.map_err(unreached)?).to_vec();
    Ok((bytes, revision))
}

/// The revision an answer names of a skill file, as its `ETag`.
fn etag(response: &Response) -> Option<Revision> {
    let tag = response.headers().get("ETag").ok().flatten()?;
    Some(Revision::new(tag.trim_matches('"').to_owned()))
}

/// Write `text` as `layer`'s skill `skill`'s file `path`, over the revision it was read at
/// where it was read; one new is written where none is. Answers the revision it wrote.
pub async fn put_skill_file(
    of: Layer,
    skill: &str,
    path: &str,
    text: String,
    read: Option<&Revision>,
) -> Result<Revision, Failure> {
    let expected = read.map(|read| ("If-Match", format!("\"{}\"", read.as_str())));
    let headers: Vec<_> = expected.into_iter().collect();
    let body = Some(("application/octet-stream", text));
    let at = skill_path(&Owner::in_layer(of), skill, path)?;
    let response = exchange("PUT", &at, body, &headers).await?;
    etag(&response).ok_or(Failure::Unreached)
}

#[derive(Serialize)]
struct Renamed<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
}

/// Give `layer`'s skill directory `skill` the name `to`, or, where `path` names a file or
/// folder within it, move that to the path `to`, over the revision a file was `read` at.
pub async fn rename_skill(
    of: Layer,
    skill: &str,
    path: &str,
    to: &str,
    read: Option<&Revision>,
) -> Result<(), Failure> {
    let renamed = match path.is_empty() {
        true => Renamed {
            name: Some(to),
            path: None,
        },
        false => Renamed {
            name: None,
            path: Some(to),
        },
    };
    let body = serde_json::to_string(&renamed).map_err(|_| Failure::Unreached)?;
    let at = skill_path(&Owner::in_layer(of), skill, path)?;
    let headers: Vec<_> = read
        .into_iter()
        .map(|read| ("If-Match", format!("\"{}\"", read.as_str())))
        .collect();
    let body = Some(("application/json", body));
    exchange("PATCH", &at, body, &headers).await.map(|_| ())
}

/// Delete `layer`'s skill directory `skill`, or the file or folder `path` within it.
pub async fn delete_skill(of: Layer, skill: &str, path: &str) -> Result<(), Failure> {
    send(
        "DELETE",
        &skill_path(&Owner::in_layer(of), skill, path)?,
        None,
    )
    .await
    .map(|_| ())
}
