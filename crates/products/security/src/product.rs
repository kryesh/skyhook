use std::{num::NonZeroU16, path::Path, sync::Arc};

use skyhook::product::{Configured, Error, Opening, Product, SessionContext};
use skyhook::{
    config::Config,
    session::{Schema, SessionError, SessionStore},
};
use skyhook_base::enums::NamedEnum;
use skyhook_base::label::escape_controls;
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::{
    Badge, BadgeTone, OwnDelegation, Presentation, Profile, RootMode, Rooting,
    form::ScopeForm,
    page::{
        Align, Block, Cell, Column, Disclosed, Page, Record, RecordKey, Section, SectionKey, Tone,
    },
};

use crate::{
    config::SecurityConfig,
    cvss::Severity,
    session::{ResearchFactory, ScopeField},
    store::{Run, Store},
};

#[derive(Clone, Copy)]
pub struct Security;

impl Security {
    /// The name its sessions record as the product that made them.
    pub(crate) fn host() -> HostName {
        "skyhook-security".parse().expect("static host identity")
    }
}

/// Why a launch is refused before its session opens.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Refused {
    #[error("{0} applies to a new run only; a resumed run keeps its own")]
    Resumed(NewRunOnly),
}

/// What only a new run chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NewRunOnly {
    Shortlist,
    Workers,
}

/// What one launch of the security product chooses, over its settings.
#[derive(Debug, Default)]
pub struct RunRequest {
    /// Shortlist threshold for a new run: the lowest severity a review judges in full.
    pub shortlist: Option<Severity>,
    /// How many agents the orchestrator's scheduler runs at once.
    pub workers: Option<NonZeroU16>,
}

impl Product for Security {
    type Settings = SecurityConfig;
    type Launch = RunRequest;

    fn profile(&self) -> Profile {
        Profile {
            host: Self::host(),
            display_name: "Skyhook Security".into(),
            root_mode: RootMode::Fixed,
            rooting: Rooting::Workspace,
            capabilities: crate::capabilities::declarations().collect(),
            required: crate::modes::marks()
                .swap_remove(&crate::modes::root())
                .expect("the root mode is embedded"),
            badge: Some(Badge {
                label: "SEC".into(),
                tone: BadgeTone::Pink,
            }),
            presentation: Presentation::Workbench,
            delegation: Some(OwnDelegation {
                name: crate::config::DELEGATION
                    .parse()
                    .expect("a delegation's name"),
                section: crate::config::MODELS.parse().expect("a section's name"),
            }),
        }
    }

    fn tables(&self) -> Schema {
        crate::store::SCHEMA
    }

    async fn configure(
        &self,
        config: &mut Config,
        settings: SecurityConfig,
        launch: RunRequest,
        context: SessionContext<'_>,
    ) -> Result<Configured, Error> {
        let shortlist = launch.shortlist.map(|_| NewRunOnly::Shortlist);
        let new_only = shortlist.or(launch.workers.map(|_| NewRunOnly::Workers));
        if let (Opening::Resume(_), Some(choice)) = (context.opening, new_only) {
            return Err(Refused::Resumed(choice).into());
        }
        let options = settings.run_options(launch.shortlist, launch.workers);
        let factory = ResearchFactory(options);
        settings.apply(config)?;
        Ok(Configured {
            warnings: settings.warnings(),
            factory: Arc::new(factory),
        })
    }

    fn fill(&self, launch: &RunRequest, form: &mut ScopeForm) {
        ScopeField::fill(form, launch);
    }

    async fn survey(
        &self,
        sessions: &Path,
        ids: Vec<SessionId>,
        open: Disclosed,
    ) -> Result<Page, Error> {
        survey(sessions, ids, open).await
    }

    /// Every session's one view is its Research page.
    async fn inspect(
        &self,
        _view: usize,
        sessions: &Path,
        session: SessionId,
        open: Disclosed,
    ) -> Result<Page, Error> {
        inspect(sessions, session, open).await
    }
}

const RUNS: SectionKey = SectionKey::new("runs");

/// The run of each of `ids` kept in `sessions`, oldest first, then the sessions of this
/// product whose run cannot be read, each with why. Sessions that are not this product's
/// are not runs.
async fn survey(sessions: &Path, ids: Vec<SessionId>, open: Disclosed) -> Result<Page, Error> {
    let host = &Security::host();
    let read = |id| async move {
        let run = match SessionStore::summary(sessions, id, host, crate::store::SCHEMA).await {
            Err(SessionError::Unsupported(_)) => return None,
            Ok(_) => read_run(sessions, id).await,
            Err(error) => Err(error.into()),
        };
        Some((id, run))
    };
    let runs = SessionStore::read_each(ids, read).await;
    let mut runs: Vec<_> = runs.into_iter().flatten().collect();
    runs.sort_by_key(|(id, run)| {
        let created = run.as_ref().ok().map(|(run, _)| run.created);
        (created.is_none(), created, *id)
    });
    let shown = open.limit(&RUNS).unwrap_or(0);
    let records = runs.iter().take(shown).map(|(id, run)| {
        let cells = match run {
            Ok((run, findings)) => vec![
                Cell::from(id.to_string()),
                run.created.to_rfc3339().into(),
                findings.to_string().into(),
            ],
            Err(error) => vec![
                Cell::from(id.to_string()),
                Cell::new(
                    format!("unavailable: {}", escape_controls(error.to_string())),
                    Tone::Error,
                ),
                Cell::from(""),
            ],
        };
        Record {
            key: RecordKey(id.to_string()),
            cells,
            detail: None,
        }
    });
    let columns = [
        ("Session", 0, Align::Left),
        ("Created", 1, Align::Left),
        ("Findings", 0, Align::Right),
    ]
    .map(|(title, priority, align)| Column {
        title: title.to_owned(),
        priority,
        align,
        sort: None,
    });
    Ok(Page {
        blocks: vec![Block::Section(Section {
            key: RUNS,
            title: "Runs".to_owned(),
            summary: None,
            total: runs.len() as u64,
            columns: columns.into(),
            records: records.collect(),
        })],
    })
}

/// Session `id`'s run, with how many findings it holds.
async fn read_run(sessions: &Path, id: SessionId) -> Result<(Run, u64), Error> {
    let store = Store::inspect(sessions, id).await?;
    let reader = store.clone();
    let read = move || {
        let run = reader.started()?.ok_or(crate::store::Error::NotFound {
            record: crate::store::Record::Run,
            id: None,
        })?;
        Ok((run, reader.coverage()?.findings))
    };
    store.reading(read).await
}

/// Saved session `session`'s run as its Research page shows it, with what `open` shows.
async fn inspect(sessions: &Path, session: SessionId, open: Disclosed) -> Result<Page, Error> {
    let store = Store::inspect(sessions, session).await?;
    let reader = store.clone();
    let read = move || Ok(reader.run_state()?.page(&reader, &open, None)?);
    store.reading(read).await
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::store::tests::{component, fixture, harness, prepared};

    /// Inspecting a saved run reads its Research page with what is shown: every record of
    /// each section, however many, when it is shown whole. A session not kept there is
    /// refused as not found.
    #[test]
    fn inspecting_a_run_reads_its_page_and_refuses_an_unknown_one() {
        let (session, store, actor) = fixture();
        let count = Disclosed::PAGE + 1;
        for index in 0..count {
            component(&store, &actor, &format!("part{index}"));
        }
        let read = |id| session.block_on(inspect(session.sessions(), id, Disclosed::whole()));
        let page = read(store.id()).unwrap();
        let records = (page.blocks.iter()).flat_map(|block| match block {
            Block::Section(section) => section.records.as_slice(),
            _ => &[],
        });
        let named = |record: &&Record| record.cells.iter().any(|c| c.text.starts_with("part"));
        assert_eq!(records.filter(named).count(), count, "{page:?}");
        let unknown = SessionId::generate().unwrap();
        let refused = read(unknown).expect_err("an unknown run is refused");
        let refused = *refused.downcast::<SessionError>().unwrap();
        assert_matches!(refused, SessionError::NotFound(id) if id == unknown);
    }

    /// The runs page lists every run kept in the sessions directory, then each session of
    /// the product whose run cannot be read; a directory with no sessions lists none.
    #[tokio::test]
    async fn the_survey_lists_each_run_and_each_it_cannot_read() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let first = configure(workspace).await;
        let listed = async || {
            let ids = SessionStore::ids(workspace).await.unwrap();
            let page = Product::survey(&Security, workspace, ids, Disclosed::whole());
            let page = page.await.unwrap();
            let [Block::Section(section)] = <[Block; 1]>::try_from(page.blocks).unwrap() else {
                panic!("the page is one section");
            };
            section
        };
        let empty = listed().await;
        assert_eq!((empty.total, empty.records.len()), (0, 0));
        let first = start(workspace, first).await;
        let second = start(workspace, configure(workspace).await).await;
        // A session whose setup never recorded its run.
        let unstarted = skyhook::agent::Harness::new(harness(workspace))
            .await
            .unwrap();
        let unstarted = unstarted
            .new_session(SessionId::generate().unwrap())
            .await
            .unwrap();
        unstarted.shutdown().await.unwrap();
        unstarted.close().await.unwrap();
        let section = listed().await;
        let keys: Vec<_> = (section.records.iter())
            .map(|record| &record.key.0)
            .collect();
        assert_eq!(section.total, 3);
        let runs = [first, second].map(|id| id.to_string());
        assert!(runs.iter().all(|run| keys[..2].contains(&run)), "{keys:?}");
        assert_eq!(keys[2], &unstarted.id().to_string());
        assert_eq!(section.records[0].cells[2].text, "0");
        assert_eq!(section.records[2].cells[1].tone, Tone::Error);
    }

    /// A new session of `workspace`, where the fixture's harness also keeps its sessions.
    fn new_session(workspace: &Path) -> SessionContext<'_> {
        SessionContext {
            sessions: workspace,
            opening: Opening::New(None),
        }
    }

    /// The product's configuration for a new session of `workspace`, once its session is
    /// prepared.
    async fn configure(workspace: &Path) -> Configured {
        let context = new_session(workspace);
        let mut config = Config::from_yaml("{}").unwrap();
        let (settings, launch) = Default::default();
        let configured = Security.configure(&mut config, settings, launch, context);
        let configured = configured.await.unwrap();
        let mut harness = harness(workspace);
        configured
            .factory
            .prepare(&mut harness, context)
            .await
            .unwrap();
        configured
    }

    /// The run a new session of `configured` starts in the terminal.
    async fn start(workspace: &Path, configured: Configured) -> SessionId {
        let context = new_session(workspace);
        let factory = &*configured.factory;
        let (harness, extension) = prepared(factory, harness(workspace), context).await;
        let session = harness
            .new_session(SessionId::generate().unwrap())
            .await
            .unwrap();
        extension.opened(&session, context).await.unwrap();
        session.shutdown().await.unwrap();
        session.close().await.unwrap();
        session.id()
    }

    /// Why a launch was refused.
    fn refusal(result: Result<Configured, Error>) -> Refused {
        let error = result.err().expect("the launch is refused");
        *error.downcast().unwrap()
    }

    /// What only a new run chooses is refused of a resumed one.
    #[tokio::test]
    async fn a_resumed_run_refuses_what_only_a_new_run_chooses() {
        let context = SessionContext {
            sessions: Path::new("unread"),
            opening: Opening::Resume(SessionId::generate().unwrap()),
        };
        let configure = async |launch: RunRequest| {
            let mut config = Config::from_yaml("{}").unwrap();
            let settings = SecurityConfig::default();
            Security
                .configure(&mut config, settings, launch, context)
                .await
        };
        let shortlist = RunRequest {
            shortlist: Some(Severity::High),
            ..RunRequest::default()
        };
        let refused = refusal(configure(shortlist).await);
        assert_matches!(refused, Refused::Resumed(NewRunOnly::Shortlist));
        let workers = RunRequest {
            workers: NonZeroU16::new(2),
            ..RunRequest::default()
        };
        let refused = refusal(configure(workers).await);
        assert_matches!(refused, Refused::Resumed(NewRunOnly::Workers));
    }
}
