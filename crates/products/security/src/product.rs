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
        crate::store::schema()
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
            warnings: Vec::new(),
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

    async fn report(&self, sessions: &Path, session: SessionId) -> Result<String, Error> {
        let store = Store::inspect(sessions, session).await?;
        let reader = store.clone();
        let read = move || Ok(serde_json::to_string(&reader.document()?)?);
        store.reading(read).await
    }
}

const RUNS: SectionKey = SectionKey::new("runs");

/// List this product's current-format runs oldest first, then the sessions whose run
/// cannot be read, each with why.
async fn survey(sessions: &Path, ids: Vec<SessionId>, open: Disclosed) -> Result<Page, Error> {
    let read = |id| async move {
        let run = match Store::inspect(sessions, id).await {
            Err(SessionError::Unsupported(_)) => return None,
            Ok(store) => read_run(store).await,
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
                    format!("Run unavailable: {}", escape_controls(error.to_string())),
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
        ("Session ID", 0, Align::Left),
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

/// The inspected session's run, with how many findings its report lists.
async fn read_run(store: Store) -> Result<(Run, u64), Error> {
    let reader = store.clone();
    let read = move || {
        let run = reader.started()?.ok_or(crate::store::Error::NotFound {
            record: crate::store::Record::Run,
            id: None,
        })?;
        Ok((run, reader.findings()?))
    };
    store.reading(read).await
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::store::tests::{component, fixture, harness, prepared};

    /// A saved run is reported from its records alone, and a session not kept there is refused
    /// as not found.
    #[test]
    fn a_saved_run_is_reported_and_an_unknown_one_refused() {
        let (session, store, actor) = fixture();
        component(&store, &actor, "parser");
        let read = |id| session.block_on(Security.report(session.sessions(), id));
        let report: crate::Report = read(store.id()).unwrap().parse().unwrap();
        assert!(report.markdown().contains("| parser | 0 | 0 |"));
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
        // Only our own session should be listed with a missing run.
        let without_run = async |host| {
            let mut config = harness(workspace);
            config.host = host;
            let harness = skyhook::agent::Harness::new(config).await.unwrap();
            let id = SessionId::generate().unwrap();
            let session = harness.new_session(id).await.unwrap();
            session.shutdown().await.unwrap();
            session.close().await.unwrap();
            id
        };
        let unstarted = without_run(Security::host()).await;
        without_run("other".parse().unwrap()).await;
        let section = listed().await;
        let keys: Vec<_> = (section.records.iter())
            .map(|record| &record.key.0)
            .collect();
        assert_eq!(section.total, 3);
        let runs = [first, second].map(|id| id.to_string());
        assert!(runs.iter().all(|run| keys[..2].contains(&run)), "{keys:?}");
        assert_eq!(keys[2], &unstarted.to_string());
        assert_eq!(section.records[0].cells[2].text, "0");
        let unavailable = &section.records[2].cells[1];
        assert_eq!(unavailable.tone, Tone::Error);
        assert!(unavailable.text.contains("no run"));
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
