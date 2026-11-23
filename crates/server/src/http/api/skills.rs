//! The management API's part for skills and instruction text: each layer's, read by any
//! signed-in caller for the system's and by its holder for an account's, and changed one
//! file at a time; and an account's effective set of both.

use axum::{
    Json, Router,
    body::Body as Raw,
    extract::{DefaultBodyLimit, State},
    http::{StatusCode, header::CONTENT_TYPE},
    routing::get,
};
use futures_util::TryStreamExt as _;
use skyhook::tool::builtins::SkillName;
use skyhook_base::limits::MAX_TEXT_BYTES;
use tokio_util::io::{ReaderStream, StreamReader};

use super::{App, Body, Done, Named, SignedIn, Text};
use crate::{
    Error,
    account::Caller,
    config::Change,
    layer::Layer,
    skills::{Instruction, Listed, Skill},
};

pub(super) fn routes() -> Router<App> {
    // JSON spells each byte of a text in at most six, `\u0001` for one, so the body of a
    // text within the bound fits however it is escaped; the text is bounded once decoded.
    let text_limit = DefaultBodyLimit::max(6 * MAX_TEXT_BYTES as usize + TEXT_ENVELOPE.len());
    Router::new()
        .route("/skills", get(effective))
        .route("/skills/{layer}", get(list))
        .route("/skills/{layer}/{skill}", get(skill).delete(delete_skill))
        .route(
            "/skills/{layer}/{skill}/{*path}",
            get(file).put(put_file).delete(delete_file),
        )
        .route("/instructions", get(effective_instructions))
        .route(
            "/instructions/{layer}",
            get(instructions)
                .put(
                    |State(app), SignedIn(caller), Named(layer), Body(Text { body })| {
                        change_instructions(app, caller, layer, Change::Put(body))
                    },
                )
                .delete(|State(app), SignedIn(caller), Named(layer)| {
                    change_instructions(app, caller, layer, Change::Delete)
                })
                .layer(text_limit),
        )
}

/// What a [`Text`] adds to its text, written compactly.
const TEXT_ENVELOPE: &str = r#"{"body":""}"#;

async fn effective(State(app): State<App>, SignedIn(caller): SignedIn) -> Json<Listed> {
    Json(app.layers.effective(caller.account.id).await)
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
    Named((layer, name)): Named<(Layer, SkillName)>,
) -> Result<Json<Skill>, Error> {
    Ok(Json(
        app.layers.skill(layer, caller.account.id, name).await?,
    ))
}

async fn delete_skill(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name)): Named<(Layer, SkillName)>,
) -> Done {
    app.layers.delete(&caller, layer, name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, SkillName, String)>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Raw), Error> {
    let file = app.layers.file(layer, caller.account.id, name, path);
    let body = Raw::from_stream(ReaderStream::new(file.await?));
    Ok(([(CONTENT_TYPE, "application/octet-stream")], body))
}

async fn put_file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, SkillName, String)>,
    body: Raw,
) -> Done {
    let body = body.into_data_stream().map_err(std::io::Error::other);
    app.layers
        .put(&caller, layer, name, path, StreamReader::new(body))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_file(
    State(app): State<App>,
    SignedIn(caller): SignedIn,
    Named((layer, name, path)): Named<(Layer, SkillName, String)>,
) -> Done {
    app.layers.delete_file(&caller, layer, name, path).await?;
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

async fn change_instructions(app: App, caller: Caller, layer: Layer, change: Change) -> Done {
    let leave = caller.leave_in(layer)?;
    app.layers.change_instructions(leave, layer, change).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, Request};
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

    /// Every account reads the system's skills and instruction text, which only an admin
    /// changes, and its own, which no other account reads.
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

        let skill = json!({"name": "shared", "description": "Shared"});
        let listed = served.read("/api/v1/skills/system", &alice).await;
        assert_eq!(listed, json!({"skills": [skill]}));
        let shown = served.read("/api/v1/skills/system/shared", &bob).await;
        let files = [
            json!({"path": "SKILL.md", "bytes": instructions.len()}),
            json!({"path": "LICENSE", "bytes": 3}),
            json!({"path": "refs/a.md", "bytes": 5}),
        ];
        assert_eq!(
            shown,
            json!({"name": "shared", "description": "Shared", "files": files})
        );
        let path = "/api/v1/skills/system/shared/SKILL.md";
        let file = served.send(Method::GET, path, &alice, None).await;
        assert_eq!(file.headers[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(file.body.as_str().unwrap().as_bytes(), instructions);
        assert_eq!(served.read("/api/v1/instructions/system", &bob).await, text);
        assert_eq!(
            served.read("/api/v1/skills", &alice).await["skills"],
            json!([{"name": "own", "description": "Mine"}, skill])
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
        let bytes = instructions.len();
        assert_eq!(
            shown["files"],
            json!([{"path": "SKILL.md", "bytes": bytes}])
        );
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
        let (users, staging) = (served.data().join("users"), served.data().join("staging"));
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
