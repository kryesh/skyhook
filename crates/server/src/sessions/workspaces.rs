//! Directories an account has explicitly saved, distinct from the roots its sessions
//! happen to use. Neither a title nor a saved directory gives access to the host.

use skyhook::db::{Db, DbResult, enum_column, params, utf8};
use skyhook::display::local::WorkspaceListing;
use skyhook_display::{ForgetWorkspace, HostId, SaveWorkspace, SavedWorkspace, WorkspacePush};

use crate::{
    Error, Server,
    account::{AccountId, Leave},
    link::{PeerId, Role, Sought, Unreachable},
};

fn stored_title(bytes: Option<Vec<u8>>) -> DbResult<Option<String>> {
    bytes
        .map(|bytes| utf8(bytes, "a workspace title"))
        .transpose()
}

fn peer(host: HostId) -> (Role, PeerId) {
    match host {
        HostId::Machine(id) => (Role::Machine, id.into()),
        HostId::Client(id) => (Role::Client, PeerId(id.0)),
    }
}

/// A saved path or a session's recorded root is already resolved. The account
/// may name it even while the host is offline or a grant has been withdrawn.
fn known(db: &Db, account: AccountId, workspace: &SaveWorkspace) -> DbResult<bool> {
    let (kind, id) = peer(workspace.host);
    let sql = "SELECT 1 FROM workspace w JOIN peer p ON p.id = w.peer
               WHERE w.account = ?1 AND w.peer = ?2 AND w.path = ?3 AND p.kind = ?4
               UNION ALL
               SELECT 1 FROM session_machine WHERE account = ?1 AND machine = ?2
                 AND workspace = ?3 AND kind = ?4
               UNION ALL
               SELECT 1 FROM session_client c JOIN session s ON s.id = c.session
               WHERE s.account = ?1 AND c.client = ?2 AND c.workspace = ?3 AND c.kind = ?4
               LIMIT 1";
    let values = params![account.0, id.0, workspace.path.as_str(), kind];
    Ok(db.query_row(sql, values, |_| Ok(()))?.is_some())
}

fn save(db: &Db, account: AccountId, workspace: SaveWorkspace) -> DbResult<SavedWorkspace> {
    let SaveWorkspace { host, path, title } = workspace;
    let (_, id) = peer(host);
    let sql = "INSERT INTO workspace (account, peer, path, title) VALUES (?1, ?2, ?3, ?4)
               ON CONFLICT (account, peer, path) DO UPDATE SET
                 title = CASE WHEN ?5 THEN excluded.title ELSE title END
               RETURNING CAST(title AS BLOB)";
    let edit = title.is_some();
    let title = title.flatten().filter(|title| !title.trim().is_empty());
    let values = params![account.0, id.0, path.as_str(), title, edit];
    let title = db
        .query_row(sql, values, |row| stored_title(row.get(0)?))?
        .flatten();
    Ok(SavedWorkspace { host, path, title })
}

fn saved(db: &Db, account: AccountId) -> DbResult<Vec<SavedWorkspace>> {
    let sql = "SELECT p.kind, w.peer, CAST(w.path AS BLOB), CAST(w.title AS BLOB)
               FROM workspace w JOIN peer p ON p.id = w.peer WHERE w.account = ?1
               ORDER BY w.peer, w.path";
    db.query(sql, params![account.0], |row| {
        Ok(SavedWorkspace {
            host: PeerId(row.get(1)?).host(enum_column(row, 0)?),
            path: utf8(row.get(2)?, "a workspace path")?,
            title: stored_title(row.get(3)?)?,
        })
    })
}

pub(crate) fn saved_on(db: &Db, peer: PeerId) -> DbResult<Vec<AccountId>> {
    let sql = "SELECT DISTINCT account FROM workspace WHERE peer = ?1";
    db.query(sql, params![peer.0], |row| Ok(AccountId(row.get(0)?)))
}

impl Server {
    pub(crate) async fn saved_workspaces(
        &self,
        account: AccountId,
    ) -> DbResult<Vec<SavedWorkspace>> {
        self.layers.system.read(move |db| saved(db, account)).await
    }

    pub(super) async fn follow_workspaces(&self, account: AccountId) -> DbResult<WorkspaceListing> {
        let notices = self.links.notices.clone();
        let followed = move || notices.workspaces(account);
        let read = move |db: &Db, changes| Ok((saved(db, account)?, changes));
        self.layers.system.read_pinned(followed, read).await
    }

    pub(crate) async fn save_workspace(
        &self,
        leave: Leave,
        workspace: SaveWorkspace,
    ) -> Result<SavedWorkspace, Error> {
        use std::ops::ControlFlow::{Break, Continue};

        let prepare = move |db: &Db| -> Result<_, Error> {
            let account = leave.stands(db)??.id;
            if known(db, account, &workspace)? {
                return Ok(Break((account, save(db, account, workspace)?)));
            }
            let machine = match workspace.host {
                HostId::Machine(machine) => machine,
                HostId::Client(client) => {
                    return Err(Error::NoPeer(Role::Client, PeerId(client.0)));
                }
            };
            let sought = Sought::Root {
                machine: machine.into(),
                workspace: workspace.path.clone().into(),
            };
            Ok(Continue((account, workspace, sought)))
        };
        let notices = self.links.notices.clone();
        let publish = move |(account, saved): (AccountId, SavedWorkspace)| {
            notices.push_workspace(account, WorkspacePush::Saved(saved.clone()));
            saved
        };
        let tell = publish.clone();
        let prepared = self
            .layers
            .system
            .write_told(prepare, move |prepared| prepared.map_break(tell))
            .await?;
        let (account, mut workspace, sought) = match prepared {
            Break(saved) => return Ok(saved),
            Continue(pending) => pending,
        };

        // Opening the stream checks the same grant as a session. Don't hold the
        // writer across the handshake; check again in the turn that saves the path.
        let root = self.links.root(account, sought.clone());
        let path = skyhook::display::local::resolve_workspace(&*root).await;
        let online = self.links.online.clone();
        let finish = move |db: &Db| {
            let account = leave.stands(db)??.id;
            match sought.settle(db, account, &online) {
                Ok(_) => {}
                Err(Unreachable::Db(error)) => return Err(error.into()),
                Err(Unreachable::Unusable(_) | Unreachable::Deleted(_)) => {
                    return Err(Error::NoPeer(Role::Machine, peer(workspace.host).1));
                }
                Err(_) => return Err(Error::UnresolvedWorkspace),
            }
            workspace.path = path.ok_or(Error::UnresolvedWorkspace)?.into();
            Ok((account, save(db, account, workspace)?))
        };
        self.layers.system.write_told(finish, publish).await
    }

    pub(crate) async fn forget_workspace(
        &self,
        leave: Leave,
        location: ForgetWorkspace,
    ) -> Result<(), Error> {
        let forget = move |db: &Db| {
            let account = leave.stands(db)??.id;
            let (kind, id) = peer(location.host);
            let sql = "DELETE FROM workspace WHERE account = ?1 AND path = ?2
                       AND peer = (SELECT id FROM peer WHERE id = ?3 AND kind = ?4)";
            let removed =
                db.execute(sql, params![account.0, location.path.as_str(), id.0, kind])?;
            Ok((removed != 0).then_some((account, location)))
        };
        let notices = self.links.notices.clone();
        self.layers
            .system
            .write_told(forget, move |removed| {
                if let Some((account, location)) = removed {
                    notices.push_workspace(account, WorkspacePush::Forgotten(location));
                }
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::{Value, json};
    use skyhook::display::Sessions;
    use skyhook_display::{
        ForgetWorkspace, HostId, Refusal, SaveWorkspace, SavedWorkspace, WorkspacePush,
        remote::SavedWorkspacesSubscription,
    };

    use crate::{
        account::tests::{caller, name},
        http::tests::{Answer, Header, answered},
        link::Role,
        sessions::{
            machine::tests::{on, workspace},
            tests::{Hosted, SPEAKS, directory, open, registered, system, tether},
        },
        tests::bounded,
    };

    async fn request(hosted: &Hosted, headers: &[Header], method: Method, body: Value) -> Answer {
        let body = (!body.is_null()).then(|| ("application/json", body.to_string().into_bytes()));
        bounded(answered(
            &hosted.app,
            method,
            "/api/v1/workspaces",
            headers,
            body,
        ))
        .await
    }

    async fn listed(hosted: &Hosted, headers: &[Header]) -> Value {
        let answer = request(hosted, headers, Method::GET, Value::Null).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.body
    }

    async fn follow(sessions: &Sessions) -> (Vec<SavedWorkspace>, SavedWorkspacesSubscription) {
        let Sessions::Remote(remote) = sessions else {
            unreachable!()
        };
        bounded(remote.subscribe_saved_workspaces()).await.unwrap()
    }

    async fn next(stream: &mut SavedWorkspacesSubscription) -> WorkspacePush {
        bounded(stream.recv()).await.unwrap()
    }

    #[tokio::test]
    async fn saved_workspaces_are_personal_and_survive_a_restart() {
        let mut hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice"]).await;
        let alice = [hosted.bearer("alice").await];
        let admin = [hosted.bearer("root").await];
        let host = json!({"machine": daemon.id});
        let home = workspace(&std::env::home_dir().unwrap());
        let location = json!({"host": host, "path": home});
        let saved = json!({"host": host, "path": home, "title": "Mine"});
        let create = json!({"host": host, "path": "~", "title": "Mine"});
        let sessions = hosted.connect("alice").await;
        let (rows, mut stream) = follow(&sessions).await;
        assert!(rows.is_empty());
        let root_sessions = hosted.connect("root").await;
        let (rows, mut admins) = follow(&root_sessions).await;
        assert!(rows.is_empty());
        let unsigned = request(&hosted, &[], Method::PUT, create.clone()).await;
        assert_eq!(unsigned.refusal(), (StatusCode::UNAUTHORIZED, "signed_out"));
        let put = request(&hosted, &alice, Method::PUT, create).await;
        assert_eq!(put.body, saved);
        let resolved: SavedWorkspace = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(
            next(&mut stream).await,
            WorkspacePush::Saved(resolved.clone())
        );
        let alias = json!({"host": host, "path": "."});
        assert_eq!(
            request(&hosted, &alice, Method::PUT, alias).await.body,
            saved
        );
        assert_eq!(listed(&hosted, &admin).await, json!([]));
        let denied = request(&hosted, &admin, Method::PUT, saved.clone()).await;
        assert_eq!(denied.refusal(), (StatusCode::NOT_FOUND, "no_machine"));
        let forget = request(&hosted, &admin, Method::DELETE, location.clone()).await;
        assert_eq!(forget.status, StatusCode::NO_CONTENT);
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        hosted
            .app
            .links
            .grant(root, daemon.id.into(), name("root"))
            .await
            .unwrap();
        let own = request(&hosted, &admin, Method::PUT, location.clone()).await;
        assert_eq!(own.body, json!({"host": host, "path": home, "title": null}));
        // Even an admin following the same machine sees only its own save.
        let own_row = serde_json::from_value(own.body.clone()).unwrap();
        assert_eq!(next(&mut admins).await, WorkspacePush::Saved(own_row));
        daemon.stop(&sessions).await;
        hosted.stop().await;
        hosted.restart().await;
        assert_eq!(listed(&hosted, &alice).await, json!([saved]));
        let sessions = hosted.connect("alice").await;
        let other = hosted.connect("alice").await;
        let (rows, mut stream) = follow(&sessions).await;
        let (also, mut second) = follow(&other).await;
        assert_eq!(rows, std::slice::from_ref(&resolved));
        assert_eq!(rows, also);
        let reset = json!({"host": host, "path": home, "title": null});
        assert_eq!(
            request(&hosted, &alice, Method::PUT, reset.clone())
                .await
                .body,
            reset
        );
        let reset = WorkspacePush::Saved(serde_json::from_value(reset).unwrap());
        assert_eq!(next(&mut stream).await, reset);
        assert_eq!(next(&mut second).await, reset);
        let change = SaveWorkspace {
            host: resolved.host,
            path: resolved.path.clone(),
            title: Some(Some("Offline".into())),
        };
        let changed = bounded(other.call(change)).await.unwrap();
        assert_eq!(changed.title.as_deref(), Some("Offline"));
        assert_eq!(
            next(&mut stream).await,
            WorkspacePush::Saved(changed.clone())
        );
        assert_eq!(next(&mut second).await, WorkspacePush::Saved(changed));
        let new = json!({"host": host, "path": "~"});
        let offline = request(&hosted, &alice, Method::PUT, new).await;
        assert_eq!(offline.status, StatusCode::UNPROCESSABLE_ENTITY);
        let forget = request(&hosted, &alice, Method::DELETE, location).await;
        assert_eq!(forget.status, StatusCode::NO_CONTENT);
        assert_eq!(listed(&hosted, &alice).await, json!([]));
        let forgotten = WorkspacePush::Forgotten(ForgetWorkspace {
            host: resolved.host,
            path: resolved.path,
        });
        assert_eq!(next(&mut stream).await, forgotten);
        assert_eq!(next(&mut second).await, forgotten);
        assert_eq!(listed(&hosted, &admin).await, json!([own.body]));
    }

    #[tokio::test]
    async fn only_the_accounts_own_session_roots_can_be_named_without_contacting_a_host() {
        let hosted = Hosted::start().await;
        let mut daemon = system(&hosted, "peer", &["alice", "root"]).await;
        let alice = [hosted.bearer("alice").await];
        let admin = [hosted.bearer("root").await];
        let sessions = hosted.connect("alice").await;
        let (_dir, path) = directory();
        let _viewer = open(&sessions, on(daemon.id, &workspace(&path)), None)
            .await
            .unwrap();
        daemon.stop(&sessions).await;
        assert_eq!(listed(&hosted, &alice).await, json!([]));
        let machine = json!({"host": {"machine": daemon.id}, "path": path, "title": "Project"});
        let refused = request(&hosted, &admin, Method::PUT, machine.clone()).await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            request(&hosted, &alice, Method::PUT, machine.clone())
                .await
                .body,
            machine
        );

        let identity = registered(&hosted, "alice").await;
        let holder = caller(&hosted.app.accounts, "alice").await;
        let links = &hosted.app.links;
        let id = links.clients(&holder.account).await.unwrap()[0].id;
        let client = json!({"host": {"client": id}, "path": path, "title": "Terminal"});
        let unserved = request(&hosted, &alice, Method::PUT, client.clone()).await;
        assert_eq!(unserved.refusal(), (StatusCode::NOT_FOUND, "no_client"));
        let terminal = tether(&hosted, &identity, &path, SPEAKS).await.unwrap();
        let _own = terminal.open("skyhook").await;
        let Sessions::Remote(remote) = &terminal.sessions else {
            unreachable!()
        };
        let saved = bounded(remote.subscribe_saved_workspaces()).await;
        assert_eq!(saved.err(), Some(Refusal::NoAccount));
        let save: SaveWorkspace = serde_json::from_value(client.clone()).unwrap();
        assert_eq!(bounded(remote.call(save)).await, Err(Refusal::NoAccount));
        let denied = request(&hosted, &admin, Method::PUT, client.clone()).await;
        assert_eq!(denied.refusal(), (StatusCode::NOT_FOUND, "no_client"));
        assert_eq!(
            request(&hosted, &alice, Method::PUT, client.clone())
                .await
                .body,
            client
        );
        assert_eq!(listed(&hosted, &alice).await, json!([machine, client]));

        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let (rows, mut stream) = follow(&sessions).await;
        assert_eq!(json!(rows), json!([machine, client]));
        bounded(
            links
                .withdraw(root, daemon.id.into(), name("alice"))
                .await
                .unwrap(),
        )
        .await;
        let edit = SaveWorkspace {
            host: HostId::Machine(daemon.id),
            path: workspace(&path).into(),
            title: Some(Some("Withdrawn".into())),
        };
        let changed = bounded(sessions.call(edit)).await.unwrap();
        assert_eq!(next(&mut stream).await, WorkspacePush::Saved(changed));
        bounded(
            links
                .revoke(root, Role::Machine, daemon.id.into())
                .await
                .unwrap(),
        )
        .await;
        bounded(
            links
                .delete(root, Role::Machine, daemon.id.into())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            next(&mut stream).await,
            WorkspacePush::Deleted(HostId::Machine(daemon.id))
        );
        assert_eq!(listed(&hosted, &alice).await, json!([client]));
        let location = ForgetWorkspace {
            host: rows[1].host,
            path: rows[1].path.clone(),
        };
        bounded(sessions.call(location.clone())).await.unwrap();
        assert_eq!(next(&mut stream).await, WorkspacePush::Forgotten(location));
        assert_eq!(listed(&hosted, &alice).await, json!([]));
    }
}
