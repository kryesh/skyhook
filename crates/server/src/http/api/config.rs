//! The management API's part for configuration: the system's layer and the caller's own,
//! of the shared configuration and of each hosted product's settings, read as the value
//! each row writes and changed a row or several rows at a time, and what each layer may
//! write of each, which a form is drawn from; the login of a provider entry that signs
//! in, beside it: begun, read, checked and signed out; and whom each of the system's
//! central MCP servers is granted to.

use axum::{
    Json, Router,
    extract::{FromRequestParts, State},
    http::{HeaderMap, StatusCode, request::Parts},
    routing::{get, post, put},
};
use serde::Deserialize;
use skyhook_config::target::MachineName;
use skyhook_display::{
    Checked, DeviceCode, ProviderLogin, Settle, identity::HostName, provider::model::ProviderName,
};

use super::{Admin, App, Body, Done, Named as Path, SignedIn, expected};
use crate::{
    Error,
    account::{AccountName, Asker, Caller, Leave},
    config::{self, Change, Grantee, Listed, Name, Named, Row, Schema},
    layer::{Expected, Layer},
    logins::Defined,
};

pub(super) fn routes() -> Router<App> {
    let rows = || {
        let put_row = |State(app), SignedIn(caller), at, headers, Body(Valued { value })| {
            change(app, caller, at, headers, Change::Put(value))
        };
        let delete_row = |State(app), SignedIn(caller), at, headers| {
            change(app, caller, at, headers, Change::Delete)
        };
        put(put_row).delete(delete_row)
    };
    let every = |change: fn(Grantee) -> Change| {
        move |State(app), Admin(leave), Path(name)| {
            granting(app, leave, name, change(Grantee::Every))
        }
    };
    let account = |change: fn(Grantee) -> Change| {
        move |State(app), Admin(leave), Path((name, account)): Path<(Name, AccountName)>| {
            granting(app, leave, name, change(Grantee::Account(account)))
        }
    };
    Router::new()
        .route("/schema/config/{layer}", get(schema))
        .route("/schema/products/{product}/{layer}", get(schema))
        .route("/config/{layer}", get(read))
        .route("/config/{layer}/changes", post(changes))
        .route("/config/{layer}/{key}", rows())
        .route("/config/{layer}/{section}/{name}", rows())
        .route("/config/{layer}/machines/{machine}/{key}", rows())
        .route(
            "/config/{layer}/machines/{machine}/{section}/{name}",
            rows(),
        )
        .route(
            "/config/{layer}/providers/{provider}/login",
            get(login).post(log_in).delete(log_out),
        )
        .route(
            "/config/{layer}/providers/{provider}/login/check",
            post(check),
        )
        .route(
            "/config/{layer}/providers/{provider}/login/attempt",
            axum::routing::delete(cancel),
        )
        .route("/config/system/mcp/{name}/grants", get(access))
        .route(
            "/config/system/mcp/{name}/grants/every",
            put(every(Change::Grant)).delete(every(Change::Withdraw)),
        )
        .route(
            "/config/system/mcp/{name}/grants/accounts/{account}",
            put(account(Change::Grant)).delete(account(Change::Withdraw)),
        )
        .route("/products/{product}/{layer}", get(read))
        .route("/products/{product}/{layer}/changes", post(changes))
        .route("/products/{product}/{layer}/{key}", rows())
        .route("/products/{product}/{layer}/{section}/{name}", rows())
}

/// A row's new value.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Valued {
    value: serde_json::Value,
}

/// A change of a save of several rows, and what it expects of its row, where it names that.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Changing {
    row: Row,
    change: Change,
    expected: Option<Expected>,
}

#[derive(Deserialize)]
struct Address {
    product: Option<HostName>,
    layer: Layer,
    machine: Option<MachineName>,
    key: Option<Name>,
    section: Option<Name>,
    name: Option<Name>,
}

impl Address {
    fn document(&self) -> Named {
        match &self.product {
            Some(product) => Named::Product(product.clone()),
            None => Named::Config,
        }
    }
}

struct Of(Layer, Named);

struct At(Layer, Named, Row);

impl FromRequestParts<App> for Of {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let Path(address) = Path::<Address>::from_request_parts(parts, app).await?;
        Ok(Self(address.layer, address.document()))
    }
}

impl FromRequestParts<App> for At {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self, Error> {
        let Path(address) = Path::<Address>::from_request_parts(parts, app).await?;
        let document = address.document();
        let row = match address {
            Address {
                machine,
                key: Some(key),
                section: None,
                name: None,
                ..
            } => Row::Value { machine, key },
            Address {
                machine,
                key: None,
                section: Some(section),
                name: Some(name),
                ..
            } => Row::Entry {
                machine,
                section,
                name,
            },
            _ => return Err(Error::NoEntry),
        };
        Ok(Self(address.layer, document, row))
    }
}

async fn read(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Of(layer, document): Of,
) -> Result<Json<Listed>, Error> {
    Ok(Json(app.configs.read(&caller, layer, document).await?))
}

/// What the layer may write of the document, as the caller would write it.
async fn schema(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Of(layer, document): Of,
) -> Result<Json<Schema>, Error> {
    Ok(Json(app.configs.schema(&caller, layer, document)?))
}

/// Make `change` to the row, where it is as the request's preconditions name.
async fn change(
    app: App,
    caller: Caller,
    At(layer, document, row): At,
    headers: HeaderMap,
    change: Change,
) -> Done {
    let leave = caller.leave_in(layer)?;
    let expected = expected(&headers, &row)?;
    let expected = Vec::from_iter(expected.map(|expected| (row.clone(), expected)));
    let changes = vec![(row, change)];
    let changed = app
        .configs
        .change(leave, layer, document, changes, expected);
    changed.await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Make each change in order, all of them or none; answer each row written with the
/// revision it is left at.
async fn changes(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Of(layer, document): Of,
    Body(changing): Body<Vec<Changing>>,
) -> Result<Json<Vec<config::Written>>, Error> {
    let leave = caller.leave_in(layer)?;
    let (mut changes, mut expectations) = (Vec::with_capacity(changing.len()), Vec::new());
    for Changing {
        row,
        change,
        expected,
    } in changing
    {
        expectations.extend(expected.map(|expected| (row.clone(), expected)));
        changes.push((row, change));
    }
    let changed = app
        .configs
        .change(leave, layer, document, changes, expectations);
    Ok(Json(changed.await?))
}

/// Whom the system's central MCP server `name` is granted to.
async fn access(
    State(app): State<App>,
    Admin(_): Admin,
    Path(name): Path<Name>,
) -> Result<Json<skyhook_display::config::effective::Access>, Error> {
    Ok(Json(app.configs.access(name).await?))
}

/// Make `change` to whom the system's central MCP server `name` is granted to, as a
/// change of that entry.
async fn granting(app: App, leave: Leave, name: Name, change: Change) -> Done {
    let changes = vec![(config::central(name), change)];
    let changed = (app.configs).change(leave, Layer::System, Named::Config, changes, Vec::new());
    changed.await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Provider {
    layer: Layer,
    provider: ProviderName,
}

async fn defined(
    app: &App,
    caller: &Caller,
    Provider { layer, provider }: Provider,
) -> Result<(Leave, Defined), Error> {
    let leave = caller.leave_in(layer)?;
    let defined = app.configs.defined(caller.account.id, layer, &provider);
    Ok((leave, defined.await?))
}

/// Begin signing the entry in with the device flow: where to enter the code, the code,
/// and which sign-in it is. The server keeps the login once the code is entered, if the
/// caller still may change the layer then.
async fn log_in(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<DeviceCode>, Error> {
    let (leave, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(
        app.logins.log_in(defined, Asker::Signed(leave)).await?,
    ))
}

/// The entry's login as the server keeps it, and its sign-in under way or the last one's
/// failure; only an admin reads the system's.
async fn login(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<ProviderLogin>, Error> {
    let (_, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(app.logins.state(defined, Settle::Now).await?))
}

/// Sign the entry out: its kept login is forgotten, and its sign-in under way ends.
async fn log_out(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Done {
    let (leave, defined) = defined(&app, &caller, entry).await?;
    app.logins.log_out(leave, defined).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// End the entry's sign-in under way, keeping the login it keeps.
async fn cancel(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Done {
    let (_, defined) = defined(&app, &caller, entry).await?;
    app.logins.cancel(defined).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Present the entry's kept login to its service, in a request that spends no quota:
/// what the service made of it.
async fn check(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Path(entry): Path<Provider>,
) -> Result<Json<Checked>, Error> {
    let (_, defined) = defined(&app, &caller, entry).await?;
    Ok(Json(app.logins.check(defined).await?))
}

#[cfg(test)]
mod tests {
    use axum::http::{
        Method,
        header::{IF_MATCH, IF_NONE_MATCH},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::http::tests::{Answer, Served};

    /// The shape of the first field keyed `key` within `shape`, at any depth.
    fn field<'a>(shape: &'a Value, key: &str) -> Option<&'a Value> {
        match shape {
            Value::Object(map) if map.get("key") == Some(&json!(key)) => map.get("shape"),
            Value::Object(map) => map.values().find_map(|inner| field(inner, key)),
            Value::Array(items) => items.iter().find_map(|inner| field(inner, key)),
            _ => None,
        }
    }

    /// A layer's description is what it may write: an account's credentials only as
    /// their values, the system's from any source, and a product's settings with the
    /// least trusted layer that writes them, which no less trusted one is offered.
    #[tokio::test]
    async fn the_schema_offers_a_user_only_literal_credentials_and_a_product_its_writer() {
        let served = Served::at("http://skyhook.example").await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let own = served.read("/api/v1/schema/config/user", &alice).await;
        assert_eq!(own["writer"], json!("user"));
        let literal = json!({"secret": "none"});
        assert_eq!(field(&own["shape"], "api_key"), Some(&literal));
        let system = served.read("/api/v1/schema/config/system", &root).await;
        let sources = field(&system["shape"], "api_key").unwrap()["secret"]["any"].as_array();
        let sources = sources.unwrap().iter().map(|source| source["name"].clone());
        assert_eq!(
            Vec::from_iter(sources),
            [json!("env"), json!("command"), json!("file")]
        );
        let asked = served.send(Method::GET, "/api/v1/schema/config/system", &alice, None);
        assert_eq!(asked.await.refusal(), (StatusCode::FORBIDDEN, "not_admin"));

        let chat = "/api/v1/schema/products/skyhook-chat/system";
        assert_eq!(served.read(chat, &root).await["writer"], json!("system"));
        let path = "/api/v1/schema/products/skyhook-chat/user";
        let refused = served.send(Method::GET, path, &alice, None).await;
        assert_eq!(refused.refusal(), (StatusCode::BAD_REQUEST, "request"));
        let message = "`skyhook-chat`'s settings are set in the system layer alone";
        let diagnostic = json!({"layer": "user", "path": [], "message": message});
        assert_eq!(refused.body["diagnostics"], json!([diagnostic]));
    }

    /// Several rows are saved in one request, all of them or none, each row written answered
    /// with the revision it is left at, and a machine's rows
    /// at the machine's paths; a row the document has no place for is refused at its row.
    #[tokio::test]
    async fn rows_are_saved_several_at_once_and_a_machines_under_it() {
        let served = Served::at("http://skyhook.example").await;
        let root = served.bearer("root").await;
        let send = async |method, path: &str, body: Value| {
            let path = format!("/api/v1/config/system/{path}");
            served.send(method, &path, &root, Some(&body)).await
        };
        let changes = json!([
            {"row": {"key": "max_child_depth"}, "change": {"put": 2}},
            {"row": {"key": "default_approvals"}, "change": {"put": "allow"}},
        ]);
        // The budget covers the whole atomic save, not each row separately.
        let mut body = changes.to_string().into_bytes();
        body.resize(crate::http::BODY_LIMIT + 1, b' ');
        let save = async |body| {
            served
                .exchange(
                    Method::POST,
                    "/api/v1/config/system/changes",
                    &root,
                    Some(("application/json", body)),
                )
                .await
        };
        assert_eq!(
            save(body.clone()).await.status,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        body.pop();
        let saved = save(body).await;
        assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
        // Each row written, at the revision it is left at.
        let written = json!([
            {"row": {"key": "max_child_depth"}, "revision": "1"},
            {"row": {"key": "default_approvals"}, "revision": "2"},
        ]);
        assert_eq!(saved.body, written);
        let misplaced = json!([
            {"row": {"key": "max_child_depth"}, "change": {"put": 3}},
            {"row": {"key": "providers"}, "change": "delete"},
        ]);
        let refused = send(Method::POST, "changes", misplaced).await;
        assert_eq!(refused.refusal(), (StatusCode::BAD_REQUEST, "request"));
        let at = &refused.body["diagnostics"][0];
        assert_eq!(
            (&at["key"], &at["path"]),
            (&json!("providers"), &json!(["providers"]))
        );
        // A machine's rows are judged for the machine as any other.
        let server = json!({"transport": "stdio", "start_command": ["db"]});
        let put = send(Method::PUT, "machines/gpu/mcp/db", json!({"value": server})).await;
        let at = &put.body["diagnostics"][0];
        assert_eq!(
            put.refusal(),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_config")
        );
        let machine = (&at["machine"], &at["section"], &at["name"]);
        assert_eq!(machine, (&json!("gpu"), &json!("mcp"), &json!("db")));
        let values = [
            ("max_child_depth", json!(2), "1"),
            ("default_approvals", json!("allow"), "2"),
        ];
        let values = values.map(
            |(key, value, revision)| json!({"key": key, "value": value, "revision": revision}),
        );
        let read = served.read("/api/v1/config/system", &root).await;
        assert_eq!(read, json!({"entries": [], "values": values}));
        // A rename answers the row it renamed to, at the revision it is left at.
        let server = json!({"transport": "streamable_http", "url": "http://127.0.0.1:9/"});
        let made = json!([{"row": {"section": "mcp", "name": "a"}, "change": {"put": server}}]);
        assert_eq!(
            send(Method::POST, "changes", made).await.status,
            StatusCode::OK
        );
        let rename = json!([{"row": {"section": "mcp", "name": "a"}, "change": {"rename": "b"}}]);
        let renamed = send(Method::POST, "changes", rename).await;
        assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
        let read = served.read("/api/v1/config/system", &root).await;
        let revision = &read["entries"][0]["revision"];
        let row = json!({"section": "mcp", "name": "b"});
        assert_eq!(renamed.body, json!([{"row": row, "revision": revision}]));
        // A row written twice in one save is answered once, at its last write.
        let twice = json!([
            {"row": {"key": "max_child_depth"}, "change": {"put": 4}},
            {"row": {"key": "max_child_depth"}, "change": {"put": 5}},
        ]);
        let saved = send(Method::POST, "changes", twice).await;
        let read = served.read("/api/v1/config/system", &root).await;
        let value = (read["values"].as_array().unwrap().iter())
            .find(|value| value["key"] == "max_child_depth")
            .cloned()
            .unwrap();
        assert_eq!(value["value"], json!(5));
        let row = json!({"key": "max_child_depth"});
        assert_eq!(
            saved.body,
            json!([{"row": row, "revision": value["revision"]}])
        );
    }

    /// A save names what it expects of its row: on a row's own path, the revision a
    /// listing gave it as an `ETag` in `If-Match`, or no row in `If-None-Match: *`; in a
    /// save of several rows, beside each change. Where the row is otherwise it is refused
    /// as stale, naming the row.
    #[tokio::test]
    async fn a_save_names_what_it_expects_of_its_row() {
        let served = Served::at("http://skyhook.example").await;
        let root = served.bearer("root").await;
        let path = "/api/v1/config/system/max_child_depth";
        let with = |header, value: String| {
            let mut headers = root.to_vec();
            headers.push((header, value));
            headers
        };
        let save = async |headers: &[_], depth: u64| {
            let body = json!({"value": depth});
            served.send(Method::PUT, path, headers, Some(&body)).await
        };
        let revision = async || {
            let read = served.read("/api/v1/config/system", &root).await;
            read["values"][0]["revision"].clone()
        };
        let stale = |answer: Answer| {
            assert_eq!(answer.refusal(), (StatusCode::PRECONDITION_FAILED, "stale"));
            let message = "max_child_depth changed since it was read";
            assert_eq!(answer.body["message"], message);
        };
        let absent = with(IF_NONE_MATCH, "*".to_owned());
        assert_eq!(save(&absent, 2).await.status, StatusCode::NO_CONTENT);
        stale(save(&absent, 3).await);
        let read = revision().await;
        let matching = with(IF_MATCH, format!("\"{}\"", read.as_str().unwrap()));
        assert_eq!(save(&matching, 3).await.status, StatusCode::NO_CONTENT);
        stale(served.send(Method::DELETE, path, &matching, None).await);

        let changes = "/api/v1/config/system/changes";
        let delete = |revision| {
            let row = json!({"key": "max_child_depth"});
            json!([{"row": row, "change": "delete", "expected": {"revision": revision}}])
        };
        stale(
            served
                .send(Method::POST, changes, &root, Some(&delete(read)))
                .await,
        );
        let now = delete(revision().await);
        let deleted = served.send(Method::POST, changes, &root, Some(&now)).await;
        assert_eq!((deleted.status, deleted.body), (StatusCode::OK, json!([])));
    }
}
