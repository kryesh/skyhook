//! The management API's part for skills and instruction text: each layer's, read by any
//! signed-in caller for the system's and by its holder for an account's, an account's
//! skill files by an admin's sign-in too, and changed one file at a time with optional
//! preconditions; and an account's effective set of both. A directory discovery skipped
//! is read and changed only by whoever may change its layer.

use axum::{
    Json, Router,
    body::Body as Raw,
    extract::{DefaultBodyLimit, State},
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_TYPE, ETAG},
    },
    routing::get,
};
use futures_util::TryStreamExt as _;
use serde::Deserialize;
use skyhook_base::limits::MAX_TEXT_BYTES;
use skyhook_display::config::Revision;
use skyhook_display::config::skill::SkillDirectory;
use skyhook_display::config::skill::SkillName;
use tokio_util::io::{ReaderStream, StreamReader};

use super::{Admin, App, Body, Done, Named, SignedIn, Text, expected};
use crate::{
    Error,
    account::{AccountName, Caller},
    layer::Layer,
    skills::{Directory, Instruction, Listed, Offered},
};

pub(super) fn routes() -> Router<App> {
    // JSON spells each byte of a text in at most six, `\u0001` for one, so the body of a
    // text within the bound fits however it is escaped; the text is bounded once decoded.
    let text_limit = DefaultBodyLimit::max(6 * MAX_TEXT_BYTES as usize + TEXT_ENVELOPE.len());
    Router::new()
        .route("/skills", get(effective))
        .route("/skills/{layer}", get(list))
        .route(
            "/skills/{layer}/{skill}",
            get(skill).delete(delete_skill).patch(rename_skill),
        )
        .route(
            "/skills/{layer}/{skill}/{*path}",
            get(file)
                .put(put_file)
                .delete(delete_file)
                .patch(rename_file),
        )
        .route(
            "/accounts/{account}/skills/{skill}/{*path}",
            get(their_file),
        )
        .route("/instructions", get(effective_instructions))
        .route(
            "/instructions/{layer}",
            get(instructions)
                .put(
                    |State(app), SignedIn(caller), Named(layer), Body(Text { body })| {
                        change_instructions(app, caller, layer, Some(body))
                    },
                )
                .delete(|State(app), SignedIn(caller), Named(layer)| {
                    change_instructions(app, caller, layer, None)
                })
                .layer(text_limit),
        )
}

/// What a [`Text`] adds to its text, written compactly.
const TEXT_ENVELOPE: &str = r#"{"body":""}"#;

async fn effective(State(app): State<App>, SignedIn(caller): SignedIn) -> Json<Offered> {
    Json(app.layers.effective(caller.account.id).await)
}

/// A skill directory's new name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renamed {
    name: SkillName,
}

/// A file's new path within its skill directory.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Moved {
    path: String,
}

async fn list(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(layer): Named<Layer>,
) -> Json<Listed> {
    Json(app.layers.list(&caller, layer).await)
}

async fn skill(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name)): Named<(Layer, Directory)>,
) -> Result<Json<SkillDirectory>, Error> {
    Ok(Json(app.layers.skill(&caller, layer, name).await?))
}

async fn delete_skill(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name)): Named<(Layer, Directory)>,
) -> Done {
    app.delete_skill(&caller, (layer, name)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_skill(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name)): Named<(Layer, Directory)>,
    Body(Renamed { name: to }): Body<Renamed>,
) -> Done {
    app.rename_skill(&caller, (layer, name), to).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The file's bytes, and as its `ETag` its revision, which a save of it names.
async fn file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, Directory, String)>,
) -> Result<([(axum::http::HeaderName, String); 2], Raw), Error> {
    let (file, revision) = app.layers.file(&caller, layer, name, path).await?;
    Ok(read_file(file, &revision))
}

/// A file of another account's own skill, to an admin's sign-in alone: its bytes, and as
/// its `ETag` its revision.
async fn their_file(
    State(app): State<App>,
    Admin(_): Admin,
    Named((account, name, path)): Named<(AccountName, Directory, String)>,
) -> Result<([(axum::http::HeaderName, String); 2], Raw), Error> {
    let (file, revision) = app.layers.their_file(account, name, path).await?;
    Ok(read_file(file, &revision))
}

/// A skill file's bytes, and as its `ETag` its revision.
fn read_file(
    file: skyhook_worker::fs::AsyncFile,
    revision: &Revision,
) -> ([(axum::http::HeaderName, String); 2], Raw) {
    let body = Raw::from_stream(ReaderStream::new(file));
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_owned()),
        etag(revision),
    ];
    (headers, body)
}

/// Answers, as its `ETag`, the revision it wrote, which the next save of the file names.
async fn put_file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, Directory, String)>,
    headers: HeaderMap,
    body: Raw,
) -> Result<(StatusCode, [(axum::http::HeaderName, String); 1]), Error> {
    let expected = expected(&headers, &path)?;
    let body = body.into_data_stream().map_err(std::io::Error::other);
    let at = (layer, name, path);
    let put = app.put_skill_file(&caller, at, expected, StreamReader::new(body));
    let written = put.await?;
    Ok((StatusCode::NO_CONTENT, [etag(&written)]))
}

/// A revision as the `ETag` that names it.
fn etag(revision: &Revision) -> (axum::http::HeaderName, String) {
    (ETAG, format!("\"{}\"", revision.as_str()))
}

/// Answers, as its `ETag`, the revision of a file moved, which its next save names.
async fn rename_file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, Directory, String)>,
    headers: HeaderMap,
    Body(Moved { path: to }): Body<Moved>,
) -> Result<axum::response::Response, Error> {
    use axum::response::IntoResponse as _;
    let expected = expected(&headers, &path)?;
    let at = (layer, name, path);
    let written = app.rename_skill_file(&caller, at, to, expected);
    Ok(match written.await? {
        Some(written) => (StatusCode::NO_CONTENT, [etag(&written)]).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    })
}

async fn delete_file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, Directory, String)>,
    headers: HeaderMap,
) -> Done {
    let expected = expected(&headers, &path)?;
    app.delete_skill_file(&caller, (layer, name, path), expected)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn effective_instructions(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
) -> Result<Json<Vec<Instruction>>, Error> {
    let given = app.layers.effective_instructions(caller.account.id);
    Ok(Json(given.await?))
}

async fn instructions(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named(layer): Named<Layer>,
) -> Result<Json<Text>, Error> {
    let body = app.layers.instructions(layer, caller.account.id).await?;
    Ok(Json(Text { body }))
}

async fn change_instructions(app: App, caller: Caller, layer: Layer, text: Option<String>) -> Done {
    let leave = caller.leave_in(layer)?;
    let notices = &app.links.notices;
    app.layers
        .change_instructions(leave, layer, text, notices)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::{
        Method, Request,
        header::{IF_MATCH, IF_NONE_MATCH},
    };
    use serde_json::json;
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        account::{Role, tests::account},
        http::{
            router,
            tests::{Answer, Header, Served},
        },
        skills::tests::placed,
        tests::until,
    };

    /// `PUT` `bytes` to the skill file at `path`, under `/api/v1/skills/`.
    async fn put(served: &Served, path: &str, headers: &[Header], bytes: &[u8]) -> Answer {
        let path = format!("/api/v1/skills/{path}");
        let body = Some(("application/octet-stream", bytes.to_vec()));
        served.exchange(Method::PUT, &path, headers, body).await
    }

    /// The path and size of each file a listing of a skill directory lists.
    fn files(skill: &serde_json::Value) -> Vec<(String, u64)> {
        let files = skill["files"].as_array().unwrap().iter();
        let file = |file: &serde_json::Value| {
            (
                file["path"].as_str().unwrap().to_owned(),
                file["bytes"].as_u64().unwrap(),
            )
        };
        files.map(file).collect()
    }

    /// `headers` with `If-Match` naming `revision`.
    fn matching(headers: &[Header], revision: &str) -> Vec<Header> {
        let mut matching = headers.to_vec();
        matching.push((IF_MATCH, revision.to_owned()));
        matching
    }

    /// Every account reads the system's skills and instruction text, which only an admin
    /// changes, and its own, which no other account reads but an admin's sign-in, which
    /// reads the files of those of them that are skills.
    #[tokio::test]
    async fn an_account_reads_the_systems_skills_and_its_own_alone() {
        let served = Served::at("http://skyhook.example").await;
        account(served.accounts(), "bob", Role::User).await;
        let (root, alice) = (served.bearer("root").await, served.bearer("alice").await);
        let bob = served.bearer("bob").await;
        let instructions = b"---\ndescription: Shared\n---\nBody";
        let shared = put(&served, "system/shared/SKILL.md", &root, instructions);
        assert_eq!(shared.await.status, StatusCode::NO_CONTENT);
        for (path, bytes) in [("refs/a.md", "notes"), ("LICENSE", "MIT")] {
            let path = format!("system/shared/{path}");
            let asset = put(&served, &path, &root, bytes.as_bytes()).await;
            assert_eq!(asset.status, StatusCode::NO_CONTENT);
        }
        // An admin may inspect skipped directories, but not staged uploads, even
        // by spelling the reserved entry with escapes.
        let staging = "/api/v1/skills/system/.skyhook%252Bstaging";
        let refused = served.send(Method::GET, staging, &root, None).await;
        assert_eq!(refused.refusal(), (StatusCode::BAD_REQUEST, "request"));
        let refused = put(&served, "system/own/SKILL.md", &alice, instructions);
        assert_eq!(
            refused.await.refusal(),
            (StatusCode::FORBIDDEN, "not_admin")
        );
        let own = put(&served, "user/own/SKILL.md", &alice, b"# Own\n\nMine");
        assert_eq!(own.await.status, StatusCode::NO_CONTENT);
        let text = json!({"body": "shared rules"});
        let path = "/api/v1/instructions/system";
        let changed = served.send(Method::PUT, path, &root, Some(&text)).await;
        assert_eq!(changed.status, StatusCode::NO_CONTENT);

        let usable = json!({"usable": {"description": "Shared"}});
        let listed = served.read("/api/v1/skills/system", &alice).await;
        let skills = listed["skills"].as_array().unwrap();
        let named = skills.iter().map(|skill| (&skill["name"], &skill["state"]));
        assert_eq!(Vec::from_iter(named), [(&json!("shared"), &usable)]);
        let shown = served.read("/api/v1/skills/system/shared", &bob).await;
        let held = [
            ("SKILL.md".to_owned(), instructions.len() as u64),
            ("LICENSE".to_owned(), 3),
            ("refs/a.md".to_owned(), 5),
        ];
        assert_eq!(files(&shown), held);
        assert_eq!(
            (&shown["layer"], &shown["state"]),
            (&json!("system"), &usable)
        );
        let path = "/api/v1/skills/system/shared/SKILL.md";
        let file = served.send(Method::GET, path, &alice, None).await;
        assert_eq!(file.headers[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(file.body.as_str().unwrap().as_bytes(), instructions);
        assert_eq!(served.read("/api/v1/instructions/system", &bob).await, text);
        let offered = |name, description, layer| json!({"name": name, "description": description, "layer": layer, "replaces": false});
        assert_eq!(
            served.read("/api/v1/skills", &alice).await["skills"],
            json!([
                offered("own", "Mine", "user"),
                offered("shared", "Shared", "system")
            ])
        );
        assert_eq!(
            served.read("/api/v1/skills/user", &bob).await["skills"],
            json!([])
        );
        for path in [
            "/api/v1/skills/user/own",
            "/api/v1/skills/user/own/SKILL.md",
        ] {
            let theirs = served.send(Method::GET, path, &bob, None);
            assert_eq!(theirs.await.refusal(), (StatusCode::NOT_FOUND, "no_skill"));
        }
        let skipped = put(&served, "user/aside/notes.md", &alice, b"aside");
        assert_eq!(skipped.await.status, StatusCode::NO_CONTENT);
        let path = "/api/v1/accounts/alice/skills/own/SKILL.md";
        let file = served.send(Method::GET, path, &root, None).await;
        assert_eq!(file.body.as_str().unwrap(), "# Own\n\nMine");
        let refused = served.send(Method::GET, path, &bob, None).await;
        assert_eq!(refused.refusal(), (StatusCode::FORBIDDEN, "not_admin"));
        let path = "/api/v1/accounts/alice/skills/aside/notes.md";
        let skipped = served.send(Method::GET, path, &root, None).await;
        assert_eq!(skipped.refusal(), (StatusCode::NOT_FOUND, "no_skill"));
    }

    /// No path a request names reaches outside its skill's directory: not by `..`
    /// however it is spelled, nor from a root, nor through a link placed in the tree;
    /// and a skill's files list no link, wherever it leads.
    #[tokio::test]
    async fn a_path_that_leaves_its_skill_is_refused() {
        let served = Served::at("http://skyhook.example").await;
        let root = served.bearer("root").await;
        let skills = served.data().join("skills");
        let instructions = "# Demo\n\nWhat it does";
        placed(&skills, "demo", instructions);
        std::fs::write(served.data().join("secret"), "outside").unwrap();
        std::os::unix::fs::symlink("../../secret", skills.join("demo/escape")).unwrap();
        std::os::unix::fs::symlink("../..", skills.join("demo/up")).unwrap();
        std::os::unix::fs::symlink("SKILL.md", skills.join("demo/inside")).unwrap();
        let shown = served.read("/api/v1/skills/system/demo", &root).await;
        let bytes = instructions.len() as u64;
        assert_eq!(files(&shown), [("SKILL.md".to_owned(), bytes)]);
        for path in [
            "../SKILL.md",
            "%2e%2e/x",
            "a/%2E%2E/%2e%2e/x",
            "/etc/passwd",
            "escape",
            "up/secret",
        ] {
            let uri = format!("/api/v1/skills/system/demo/{path}");
            // Deleting `escape` deletes the link, which is inside the skill.
            let methods = [Method::GET, Method::PUT, Method::DELETE];
            for method in methods
                .into_iter()
                .filter(|method| path != "escape" || method != Method::DELETE)
            {
                let body = Some(("application/octet-stream", b"x".to_vec()));
                let left = served.exchange(method.clone(), &uri, &root, body).await;
                assert_eq!(
                    left.refusal(),
                    (StatusCode::BAD_REQUEST, "request"),
                    "{method} {path}"
                );
            }
        }
        assert_eq!(
            std::fs::read(served.data().join("secret")).unwrap(),
            b"outside"
        );
    }

    /// A `SKILL.md` the library would not admit is refused, and the skill is as it was:
    /// one that is kept, and one that is not made.
    #[tokio::test]
    async fn an_invalid_skill_md_is_refused_and_leaves_the_skill_as_it_was() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        let made = put(
            &served,
            "user/demo/SKILL.md",
            &alice,
            b"# Demo\n\nWhat it does",
        );
        assert_eq!(made.await.status, StatusCode::NO_CONTENT);
        let skills = served.read("/api/v1/skills/user", &alice).await;
        for path in ["user/demo/SKILL.md", "user/fresh/SKILL.md"] {
            let invalid = put(&served, path, &alice, b"---\ndescription: [x]\n---\nBody");
            let invalid = invalid.await;
            assert_eq!(
                invalid.refusal(),
                (StatusCode::UNPROCESSABLE_ENTITY, "invalid_skill"),
                "{path}"
            );
            let message = invalid.body["message"].as_str().unwrap();
            assert!(message.starts_with("invalid YAML frontmatter"), "{message}");
        }
        assert_eq!(served.read("/api/v1/skills/user", &alice).await, skills);
        let accounts = walk(&served.data().join("users"));
        let account = accounts.last().unwrap();
        assert_eq!(
            walk(&account.join("skills/demo")),
            [account.join("skills/demo/SKILL.md")]
        );
        assert!(!account.join("skills/fresh").exists());
    }

    /// Conditions are optional. A refused save or deletion leaves both the current
    /// contents and the revision that a successful save returned.
    #[tokio::test]
    async fn skill_file_saves_and_deletions_honour_their_preconditions() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        let path = "user/demo/notes.md";
        let file = "/api/v1/skills/user/demo/notes.md";
        let save =
            async |headers: &[Header], bytes: &[u8]| put(&served, path, headers, bytes).await;
        let delete =
            async |headers: &[Header]| served.send(Method::DELETE, file, headers, None).await;
        let stale = |answer: Answer| {
            assert_eq!(answer.refusal(), (StatusCode::PRECONDITION_FAILED, "stale"));
        };
        let mut absent = alice.to_vec();
        absent.push((IF_NONE_MATCH, "*".to_owned()));
        let any = matching(&alice, "*");
        stale(save(&any, b"not there").await);
        assert_eq!(save(&absent, b"first").await.status, StatusCode::NO_CONTENT);
        let read = served.send(Method::GET, file, &alice, None).await;
        let first = matching(&alice, read.headers[ETAG].to_str().unwrap());
        let saved = save(&first, b"second").await;
        assert_eq!(saved.status, StatusCode::NO_CONTENT);
        let second = matching(&alice, saved.headers[ETAG].to_str().unwrap());
        for headers in [
            first,
            absent.clone(),
            matching(&absent, "*"),
            matching(&second, "*"),
        ] {
            stale(save(&headers, b"third").await);
            stale(delete(&headers).await);
        }
        let read = served.send(Method::GET, file, &alice, None).await;
        assert_eq!(read.body.as_str().unwrap(), "second");
        assert_eq!(read.headers[ETAG], saved.headers[ETAG]);
        assert_eq!(save(&any, b"third").await.status, StatusCode::NO_CONTENT);
        assert_eq!(save(&alice, b"fourth").await.status, StatusCode::NO_CONTENT);
        let read = served.send(Method::GET, file, &alice, None).await;
        let current = matching(&alice, read.headers[ETAG].to_str().unwrap());
        assert_eq!(delete(&current).await.status, StatusCode::NO_CONTENT);
        assert_eq!(save(&absent, b"new").await.status, StatusCode::NO_CONTENT);
        assert_eq!(delete(&alice).await.status, StatusCode::NO_CONTENT);
    }

    /// The API keeps an edited script executable without granting anyone else
    /// read or write access. A new file starts private and non-executable.
    #[tokio::test]
    async fn a_skill_file_edit_keeps_execute_bits() {
        use std::os::unix::fs::PermissionsExt as _;
        let served = Served::at("http://skyhook.example").await;
        let root = served.bearer("root").await;
        let file = served.data().join("skills/demo/run");
        let mode = || file.metadata().unwrap().permissions().mode() & 0o7777;
        let save = async |bytes: &[u8]| {
            let saved = put(&served, "system/demo/run", &root, bytes).await;
            assert_eq!(saved.status, StatusCode::NO_CONTENT);
        };
        save(b"first").await;
        assert_eq!(mode(), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o754)).unwrap();
        save(b"second").await;
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert_eq!(mode(), 0o710);
    }

    /// A file renamed within its skill keeps its bytes and leaves nothing at its old
    /// path; a skill renamed keeps its files; neither takes a path or name that is there,
    /// nor moves its `SKILL.md`, and no directory moves into itself.
    #[tokio::test]
    async fn a_renamed_file_keeps_its_bytes_and_leaves_no_old_path() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        let made = put(
            &served,
            "user/demo/SKILL.md",
            &alice,
            b"# Demo

Does",
        )
        .await;
        assert_eq!(made.status, StatusCode::NO_CONTENT);
        for path in ["notes.md", "kept.md"] {
            let path = format!("user/demo/{path}");
            let made = put(&served, &path, &alice, path.as_bytes()).await;
            assert_eq!(made.status, StatusCode::NO_CONTENT);
        }
        let patch = async |path: &str, body: serde_json::Value| {
            let path = format!("/api/v1/skills/user/{path}");
            served.send(Method::PATCH, &path, &alice, Some(&body)).await
        };
        let moved = patch("demo/notes.md", json!({"path": "refs/notes.md"})).await;
        assert_eq!(moved.status, StatusCode::NO_CONTENT, "{}", moved.body);
        // It answers the revision the file is at under its new path.
        let file = "/api/v1/skills/user/demo/refs/notes.md";
        let read = served.send(Method::GET, file, &alice, None).await;
        assert_eq!(moved.headers[ETAG], read.headers[ETAG]);
        let taken = patch("demo/kept.md", json!({"path": "refs/notes.md"})).await;
        assert_eq!(taken.refusal(), (StatusCode::CONFLICT, "taken"));
        let instructions = patch("demo/SKILL.md", json!({"path": "README.md"})).await;
        assert_eq!(
            instructions.refusal(),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_skill")
        );
        let into = patch("demo/refs", json!({"path": "refs/inner"})).await;
        assert_eq!(into.refusal(), (StatusCode::BAD_REQUEST, "request"));
        let other = put(&served, "user/other/SKILL.md", &alice, b"# Other\n\nElse").await;
        assert_eq!(other.status, StatusCode::NO_CONTENT);
        let onto = patch("other", json!({"name": "demo"})).await;
        assert_eq!(onto.refusal(), (StatusCode::CONFLICT, "taken"));
        let renamed = patch("demo", json!({"name": "kit"})).await;
        assert_eq!(renamed.status, StatusCode::NO_CONTENT, "{}", renamed.body);
        let shown = served.read("/api/v1/skills/user/kit", &alice).await;
        let held = [("SKILL.md", 12), ("kept.md", 17), ("refs/notes.md", 18)];
        let held = held.map(|(path, bytes)| (path.to_owned(), bytes));
        assert_eq!(files(&shown), held);
        let file = "/api/v1/skills/user/kit/refs/notes.md";
        let read = served.send(Method::GET, file, &alice, None).await;
        assert_eq!(read.body.as_str().unwrap(), "user/demo/notes.md");
        let gone = served.send(Method::GET, "/api/v1/skills/user/demo", &alice, None);
        assert_eq!(gone.await.refusal(), (StatusCode::NOT_FOUND, "no_skill"));
    }

    /// An upload whose caller's sign-in ends while its body arrives leaves no file, and
    /// nothing it made for the file.
    #[tokio::test]
    async fn an_upload_whose_leave_ends_before_it_lands_leaves_no_file() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(1);
        let mut receiver = receiver;
        let received = futures_util::stream::poll_fn(move |context| receiver.poll_recv(context));
        let body = Raw::from_stream(received);
        let mut request = Request::builder()
            .method(Method::PUT)
            .uri("/api/v1/skills/user/demo/notes/a.md");
        for (header, value) in &alice {
            request = request.header(header, value);
        }
        let request = request.body(body).unwrap();
        let answered = tokio::spawn(router(served.app.clone()).oneshot(request));
        sender.send(Ok(b"first".to_vec())).await.unwrap();
        let (users, staging) = (
            served.data().join("users"),
            served.data().join(crate::layer::STAGING),
        );
        // The body is being staged once its file is there.
        until(async || walk(&staging).pop()).await;
        let ended = served.send(Method::POST, "/api/v1/sign-out", &alice, None);
        assert_eq!(ended.await.status, StatusCode::NO_CONTENT);
        sender.send(Ok(b" and last".to_vec())).await.unwrap();
        drop(sender);
        let answer = answered.await.unwrap().unwrap();
        assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(walk(&users), Vec::<std::path::PathBuf>::new());
        assert_eq!(walk(&staging), Vec::<std::path::PathBuf>::new());
    }

    /// Every entry under `directory`, deepest first; none when there is no directory.
    fn walk(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return Vec::new();
        };
        let entries = entries.map(|entry| entry.unwrap().path());
        entries
            .flat_map(|path| walk(&path).into_iter().chain([path]))
            .collect()
    }

    /// An instruction text is bounded by the library's bound on an instruction file, as
    /// text: one at the bound is taken however much its JSON escapes it, and one byte
    /// more is refused.
    #[tokio::test]
    async fn an_instruction_text_is_bounded() {
        let served = Served::at("http://skyhook.example").await;
        let alice = served.bearer("alice").await;
        let path = "/api/v1/instructions/user";
        let text = |character: &str, bytes: u64| json!({"body": character.repeat(bytes as usize)});
        let escaped = text("\u{1}", MAX_TEXT_BYTES);
        let taken = served.send(Method::PUT, path, &alice, Some(&escaped)).await;
        assert_eq!(taken.status, StatusCode::NO_CONTENT);
        let longer = text("\u{1}", MAX_TEXT_BYTES + 1);
        let refused = served.send(Method::PUT, path, &alice, Some(&longer)).await;
        assert_eq!(refused.status, StatusCode::PAYLOAD_TOO_LARGE);
        let longer = text("x", MAX_TEXT_BYTES + 1);
        let refused = served.send(Method::PUT, path, &alice, Some(&longer)).await;
        assert_eq!(
            refused.refusal(),
            (StatusCode::PAYLOAD_TOO_LARGE, "too_large")
        );
    }
}
