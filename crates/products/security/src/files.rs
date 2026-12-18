//! The run's files, which its session's root keeps with the workspace's sessions: the
//! artifacts the run's agents put there, and the reports generated from the store.
//! Each is reached through the root's files alone, wherever the root is.

use skyhook::tool::{RootFiles, ToolError};
use skyhook_base::failure::Failure;
use skyhook_base::path::TargetPath;
use skyhook_display::identity::SessionId;
use skyhook_worker::op::PathKind;

use crate::store::TestArtifact;

/// Where the run of `session` keeps `folder`, from its root's workspace.
fn place(session: SessionId, folder: &str) -> String {
    format!(".skyhook/sessions/{session}/{folder}")
}

/// Where the run's test artifacts live; test records reference files below it.
pub(crate) fn artifacts(session: SessionId) -> String {
    place(session, "artifacts")
}

/// Where the run's current reports are written, a folder per root flaw.
pub(crate) fn reports(session: SessionId) -> String {
    place(session, "reports")
}

/// The run's artifacts directory as its root spells it, for the agents that work
/// there.
pub(crate) async fn artifact_root(
    root: &RootFiles,
    session: SessionId,
) -> Result<TargetPath, ToolError> {
    let paths = [(artifacts(session).into(), PathKind::Existing)];
    let [resolved] = root.resolve_each(paths).await?;
    Ok(resolved.spelled)
}

/// The digest of each of `artifacts`, in their order, as the run's root holds the file
/// its reference names now. A reference named twice is refused before the root is asked.
pub(crate) async fn digests(
    root: &RootFiles,
    session: SessionId,
    artifacts: &[TestArtifact],
) -> Result<Vec<[u8; 32]>, ToolError> {
    let mut seen = std::collections::BTreeSet::new();
    if let Some(twice) = artifacts
        .iter()
        .find(|artifact| !seen.insert(&artifact.reference))
    {
        let reference = &twice.reference;
        let refused = format!("test artifact {reference}: referenced twice");
        return Err(ToolError::invalid_arguments(refused));
    }
    // A test without artifacts asks nothing of the root.
    if artifacts.is_empty() {
        return Ok(Vec::new());
    }
    let directory = self::artifacts(session);
    let named = |artifact: &TestArtifact| {
        let path = format!("{directory}/{}", artifact.reference);
        (path.into(), PathKind::Existing)
    };
    let resolved = root.resolve(artifacts.iter().map(named).collect()).await?;
    let files = resolved.into_iter().map(|sought| Ok(sought.found?.path));
    let files = files.collect::<Result<_, Failure>>()?;
    Ok(root.digest(files).await??)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook::db::params;

    use super::*;
    use crate::{
        capabilities::SecurityCapability,
        store::{Store, stored, tests::scenario},
        tools::tests::{Fixture, capabilities},
    };

    /// A test records each artifact's digest as the run's root reads the file when it is
    /// recorded; one whose artifact is not there is refused, naming it, and so is one
    /// naming an artifact twice.
    #[tokio::test]
    async fn a_test_records_its_artifacts_digests() {
        let test = SecurityCapability::Test.capability();
        let fixture = Fixture::new(capabilities([test])).await;
        let store = Store::of_session(fixture.session.store().extension()).unwrap();
        let id = scenario(&store, fixture.session.root_agent(), "decoder").candidate;
        let directory = fixture.root.path().join(artifacts(store.id()));
        std::fs::create_dir_all(&directory).unwrap();
        for name in ["attack.txt", "control.txt"] {
            std::fs::write(directory.join(name), name).unwrap();
        }
        let test = |third: Option<&str>| {
            let artifact = |(name, role): (&str, &str)| json!({"reference": name, "role": role});
            let artifacts: Vec<_> = [("attack.txt", "attack"), ("control.txt", "control")]
                .into_iter()
                .chain(third.map(|name| (name, "notes")))
                .map(artifact)
                .collect();
            let test = json!({"candidate": id, "result": "confirmed", "note": "ran",
                "artifacts": artifacts});
            fixture.call("research_test", test)
        };
        let refused = test(Some("gone.txt")).await;
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains("gone.txt"), "{error}");
        let refused = test(Some("attack.txt")).await;
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("test artifact attack.txt: referenced twice"),
            "{error}"
        );
        let recorded = test(None).await["result"].as_i64().unwrap();
        for name in ["attack.txt", "control.txt"] {
            let digest: Vec<u8> = (store.read(|db| {
                let sql = "SELECT digest FROM test_artifact WHERE test=?1 AND path=?2";
                stored(db, sql, params![recorded, name], |row| Ok(row.get(0)?))
            }))
            .unwrap();
            assert_eq!(digest, skyhook_base::hex::Sha256::of(name).as_bytes());
        }
        fixture.close().await;
    }
}
