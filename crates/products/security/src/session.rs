use std::sync::{Arc, Mutex};

use skyhook::agent::{HarnessConfig, HostSession, HostStateFuture, SessionHandle};
use skyhook_display::identity::{AgentId, SessionId};
use skyhook_display::session::{HostCursor, HostEvent};

use skyhook::product::{
    Error, HookFuture, Opening, SessionContext, SessionExtension, SessionFactory,
};
use skyhook_display::product::{
    form::{Choice, Field, FieldKind, ScopeForm, ScopeReply},
    page::{Disclosed, Page},
};

use crate::{
    cvss::Severity,
    files,
    product::RunRequest,
    prompts, research_view,
    store::{EventId, RunFacts, RunOptions, RunState, Store, TaskJobs, Workable},
    tools,
};

/// The scope form's pages, in order: a new session is a new run.
#[derive(Clone, Copy)]
pub(crate) enum ScopeField {
    Shortlist,
    Workers,
}

impl ScopeField {
    const ALL: [Self; 2] = [Self::Shortlist, Self::Workers];

    fn field(self, options: &RunOptions) -> Field {
        let choice = |labels: &[&str], selected: usize| {
            let options = labels.iter().map(|label| (*label).to_owned()).collect();
            FieldKind::Choice(Choice::new(options, selected).expect("the selection is listed"))
        };
        let integer = |value: std::num::NonZeroU16| FieldKind::Integer {
            value: value.get(),
            range: 1..=u16::MAX,
        };
        match self {
            Self::Shortlist => Field {
                name: "Shortlist".into(),
                prompt: "The lowest conditional severity that sends a candidate to review; lower-rated candidates stay recorded".into(),
                kind: choice(
                    &Severity::ALL.map(|severity| severity.as_str()),
                    Severity::ALL
                        .iter()
                        .position(|severity| *severity == options.threshold)
                        .expect("severity is listed"),
                ),
            },
            Self::Workers => Field {
                name: "Workers".into(),
                prompt: "How many agents the orchestrator's scheduler runs at once".into(),
                kind: integer(options.workers),
            },
        }
    }

    /// The scope form showing `options`.
    fn form(options: &RunOptions, message: String) -> ScopeForm {
        ScopeForm {
            title: "Scope".to_owned(),
            fields: Self::ALL.iter().map(|field| field.field(options)).collect(),
            message,
        }
    }

    /// `options` with a form's answers applied, field by field in form order.
    fn answered(mut options: RunOptions, reply: &ScopeReply) -> RunOptions {
        for (field, value) in Self::ALL.iter().zip(reply) {
            match field {
                Self::Shortlist
                    if let Some(&threshold) =
                        value.choice().and_then(|at| Severity::ALL.get(at)) =>
                {
                    options.threshold = threshold;
                }
                Self::Workers
                    if let Some(workers) = value.integer().and_then(std::num::NonZeroU16::new) =>
                {
                    options.workers = workers;
                }
                Self::Shortlist | Self::Workers => {}
            }
        }
        options
    }

    /// `form`, in this order, showing what `launch` chooses where it chooses it: the
    /// answers that choose it for a new session.
    pub(crate) fn fill(form: &mut ScopeForm, launch: &RunRequest) {
        let select = |choice: &Choice, at: Option<usize>| {
            let selected = at.and_then(|at| Choice::new(choice.options().to_vec(), at));
            selected.map(FieldKind::Choice)
        };
        for (field, held) in Self::ALL.iter().zip(&mut form.fields) {
            let filled = match (field, &held.kind) {
                (Self::Shortlist, FieldKind::Choice(choice)) => {
                    let chosen = launch.shortlist;
                    let at =
                        chosen.and_then(|chosen| Severity::ALL.iter().position(|at| *at == chosen));
                    select(choice, at)
                }
                (Self::Workers, FieldKind::Integer { range, .. }) => {
                    let workers = launch.workers.map(std::num::NonZeroU16::get);
                    let workers = workers.filter(|workers| range.contains(workers));
                    workers.map(|value| FieldKind::Integer {
                        value,
                        range: range.clone(),
                    })
                }
                _ => None,
            };
            if let Some(kind) = filled {
                held.kind = kind;
            }
        }
    }
}

/// Its new sessions start from its options; a resumed session keeps its run's.
#[derive(Clone)]
pub(crate) struct ResearchFactory(pub(crate) RunOptions);

impl SessionFactory for ResearchFactory {
    fn form(&self, context: SessionContext<'_>) -> Option<ScopeForm> {
        if let Opening::Resume(_) = context.opening {
            return None;
        }
        Some(ScopeField::form(
            &self.0,
            "Analyze the workspace.".to_owned(),
        ))
    }

    fn prepare<'a>(
        &'a self,
        config: &'a mut HarnessConfig,
        context: SessionContext<'a>,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            // A new session's form answers, when the terminal sent them, over the defaults.
            let options = match context.opening {
                Opening::New(Some(reply)) => ScopeField::answered(self.0, reply),
                Opening::New(None) | Opening::Resume(_) => self.0,
            };
            let dropped = crate::modes::drop_unworkable(&mut config.modes.modes);
            config.warnings.extend(dropped);
            let research = Arc::new(ResearchSession {
                options,
                workable: Workable::of(&config.modes.modes),
                artifacts: Default::default(),
                facts: Arc::default(),
                page: Mutex::default(),
                opened: research_view::Opened::now(),
                quiet: Default::default(),
            });
            config.prompts = prompts::prompts();
            config.tools = tools::registry()?;
            config.extension = research;
            Ok(())
        })
    }
}

/// A security session's resources: the run lives in the session itself, so each hook
/// reads it from the session it is handed.
pub(crate) struct ResearchSession {
    /// A new run's options.
    options: RunOptions,
    /// What the session's modes can work, which the run records as it opens.
    workable: Workable,
    /// The run's artifacts directory, as its root spelled it when the orchestrator's host
    /// state first named it.
    artifacts: tokio::sync::OnceCell<skyhook_base::path::TargetPath>,
    /// The run's facts the orchestrator's host state or the Research page last read, reused
    /// until research or a task's job moves on.
    facts: Arc<Cached<Watermark, RunFacts>>,
    /// The last completed page. The host takes one page at a time.
    page: Mutex<Option<Arc<Displayed>>>,
    opened: research_view::Opened,
    /// Each agent found with nothing to be told at a research generation and cursor: it stays
    /// so until research is written.
    quiet: Mutex<std::collections::HashMap<AgentId, (u64, Option<HostCursor>)>>,
}

/// A disclosure change needs the same state, including the open tests of candidates
/// that may not have been visible on the previous page.
struct Displayed {
    mark: Watermark,
    open: Disclosed,
    state: Arc<RunState>,
    page: Arc<Page>,
}

impl Displayed {
    fn read(
        previous: Option<&Arc<Self>>,
        store: &Store,
        mark: Watermark,
        facts: Arc<RunFacts>,
        open: Disclosed,
        opened: research_view::Opened,
    ) -> crate::store::Result<Arc<Self>> {
        let same = previous.filter(|last| last.mark == mark);
        if let Some(last) = same
            && last.open == open
        {
            return Ok(Arc::clone(last));
        }
        let state = match same {
            Some(last) => Arc::clone(&last.state),
            None => {
                let coverage = previous
                    .filter(|last| last.mark.research == mark.research)
                    .map(|last| Arc::clone(&last.state.coverage));
                Arc::new(store.page_state(facts, coverage)?)
            }
        };
        let reuse = same.map(|last| (&last.open, last.page.as_ref()));
        let page = state.page_from(store, &open, Some(opened), reuse)?;
        Ok(Arc::new(Self {
            mark,
            open,
            state,
            page: Arc::new(page),
        }))
    }
}

/// Only readers of the same key share work. A later key can replace it immediately.
struct Cached<K, T>(Mutex<Option<(K, SharedRead<T>)>>);

type SharedRead<T> = Arc<tokio::sync::Mutex<Option<Arc<T>>>>;

enum Read<R, W> {
    Ready(R),
    Waiting(W),
}

impl<K, T> Default for Cached<K, T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<K: Clone + PartialEq, T> Cached<K, T> {
    /// Never occupy a reader waiting for another reader. Hand the pending read back
    /// to the async caller, which can wait and try in a new snapshot.
    fn get<E>(
        &self,
        key: &K,
        read: impl FnOnce(Option<(K, Arc<T>)>) -> Result<T, E>,
    ) -> Result<Read<Arc<T>, SharedRead<T>>, E> {
        let (shared, previous) = {
            let mut slot = self.0.lock().expect("research cache");
            match &*slot {
                Some((cached, shared)) if cached == key => (Arc::clone(shared), None),
                _ => {
                    let shared = Arc::default();
                    let previous = slot.replace((key.clone(), Arc::clone(&shared)));
                    (shared, previous)
                }
            }
        };
        let Ok(mut value) = shared.try_lock() else {
            return Ok(Read::Waiting(shared));
        };
        if let Some(done) = &*value {
            return Ok(Read::Ready(Arc::clone(done)));
        }
        let previous = previous.and_then(|(key, cell)| Some((key, cell.try_lock().ok()?.clone()?)));
        let result = Arc::new(read(previous)?);
        *value = Some(Arc::clone(&result));
        Ok(Read::Ready(result))
    }
}

/// One session's research as of its write generation.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Generation {
    session: SessionId,
    generation: Option<u64>,
    through: Option<EventId>,
}

/// One session's research as of its write generation and where its tasks' jobs stand: a task's
/// job changing state is no research write, yet it moves what is running, exhausted or being
/// proven, and the state the page shows the task in. No other job bears on the research.
#[derive(Clone, PartialEq, Eq)]
struct Watermark {
    research: Generation,
    tasks: TaskJobs,
}

impl Watermark {
    fn of(store: &Store, generation: Option<u64>) -> crate::store::Result<Self> {
        Ok(Self {
            research: Generation {
                session: store.id(),
                generation,
                through: store.through()?,
            },
            tasks: store.task_jobs()?,
        })
    }
}

impl SessionExtension for ResearchSession {
    /// Only the orchestrator steers the run; the agents it starts get what their work needs
    /// in their briefs.
    fn state<'a>(&'a self, session: HostSession<'a>, agent: &'a AgentId) -> HostStateFuture<'a> {
        Box::pin(async move {
            if !agent.path().is_empty() {
                return None;
            }
            let text = match self.root_state(session).await {
                Ok(text) => text,
                Err(error) => format!("research state unavailable: {error}"),
            };
            text.parse().ok()
        })
    }

    /// What others changed of the work the agent's job began, since its cursor.
    fn events<'a>(
        &'a self,
        session: HostSession<'a>,
        agent: &'a AgentId,
        since: Option<HostCursor>,
    ) -> HookFuture<'a, Option<HostEvent>> {
        Box::pin(async move {
            let store = Store::of(session.tables);
            let generation = store.generation();
            let quiet = |generation| {
                let quiet = self.quiet.lock().expect("research quiet agents");
                quiet.get(agent) == Some(&(generation, since))
            };
            if generation.is_some_and(quiet) {
                return Ok(None);
            }
            let after = since
                .map(|cursor| EventId::try_from(cursor.get()))
                .transpose()?;
            let (reader, actor) = (store.clone(), agent.clone());
            let read = store.reading(move || reader.changes(&actor, after).map_err(Error::from));
            match read.await? {
                Some((through, changes)) => {
                    let serde_json::Value::Object(view) = serde_json::to_value(changes)? else {
                        return Err("research changes are not an object".into());
                    };
                    Ok(Some(HostEvent {
                        through: HostCursor::try_from(i64::from(through))?,
                        view: view.try_into()?,
                    }))
                }
                None => {
                    if let Some(generation) = generation {
                        let mut quiet = self.quiet.lock().expect("research quiet agents");
                        quiet.insert(agent.clone(), (generation, since));
                    }
                    Ok(None)
                }
            }
        })
    }

    fn views(&self) -> &[&'static str] {
        research_view::VIEWS
    }

    fn refresh(
        &self,
        view: usize,
        session: SessionHandle,
        open: Disclosed,
    ) -> HookFuture<'_, Arc<Page>> {
        Box::pin(async move {
            if view >= research_view::VIEWS.len() {
                return Err(skyhook::product::unoffered());
            }
            let store = Store::of_session(session.store().extension())?;
            self.display(store, open).await
        })
    }

    fn opened<'a>(
        &'a self,
        session: &'a SessionHandle,
        context: SessionContext<'a>,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            let store = Store::of_session(session.store().extension())?;
            let opened = store.clone();
            let reader = store.clone();
            let started = store
                .reading(move || reader.started().map_err(Error::from))
                .await?
                .is_some();
            if let (false, Opening::Resume(_)) = (started, context.opening) {
                session
                    .record_status(
                        session.root_agent().clone(),
                        "The run's setup was interrupted; it starts now under this launch's settings.".to_owned(),
                    )
                    .await?;
            }
            let options = (!started).then_some(self.options);
            let workable = self.workable.clone();
            store
                .writing(move || {
                    opened.open_run(options, &workable)?;
                    Ok::<_, Error>(())
                })
                .await?;
            Ok(())
        })
    }

    fn scope<'a>(&'a self, session: &'a SessionHandle) -> HookFuture<'a, Option<ScopeForm>> {
        Box::pin(async move {
            let store = Store::of_session(session.store().extension())?;
            let reader = store.clone();
            let run = store
                .reading(move || reader.started().map_err(Error::from))
                .await?;
            // A run whose set-up was interrupted starts under this launch's options.
            let options = run.map_or(self.options, |run| run.options);
            Ok(Some(ScopeField::form(&options, String::new())))
        })
    }
}

impl ResearchSession {
    async fn root_state(&self, session: HostSession<'_>) -> Result<String, Error> {
        let store = Store::of(session.tables);
        let artifacts = files::artifact_root(session.root, store.id());
        let artifacts = self.artifacts.get_or_try_init(|| artifacts).await?;
        let facts = self.project(store, |_, _, facts| Ok(facts)).await?;
        Ok(facts.state(artifacts))
    }

    async fn display(&self, store: Store, open: Disclosed) -> Result<Arc<Page>, Error> {
        let previous = self.page.lock().expect("research page").clone();
        let opened = self.opened;
        let shown = self
            .project(store, move |store, mark, facts| {
                Displayed::read(previous.as_ref(), store, mark, facts, open, opened)
            })
            .await?;
        let page = Arc::clone(&shown.page);
        *self.page.lock().expect("research page") = Some(shown);
        Ok(page)
    }

    /// Pin the watermark, the projections it names and all section and detail reads
    /// to one snapshot. A write while drawing it prompts the next refresh, not a retry.
    async fn project<T: Send + 'static>(
        &self,
        store: Store,
        mut project: impl FnOnce(&Store, Watermark, Arc<RunFacts>) -> crate::store::Result<T>
        + Send
        + 'static,
    ) -> Result<T, Error> {
        loop {
            let (reader, cache) = (store.clone(), self.facts.clone());
            let read = move || {
                // Sample before BEGIN: a newer announcement must not name an older snapshot.
                let generation = reader.generation();
                reader.read(|_| {
                    let mark = Watermark::of(&reader, generation)?;
                    let facts = cache.get(&mark, |previous| match previous {
                        Some((prior, facts)) if prior.research == mark.research => {
                            reader.refresh_facts(&facts)
                        }
                        _ => reader.run_facts(),
                    })?;
                    match facts {
                        Read::Ready(facts) => project(&reader, mark, facts).map(Read::Ready),
                        Read::Waiting(waiting) => Ok(Read::Waiting((waiting, project))),
                    }
                })
            };
            match store.reading(read).await? {
                Read::Ready(done) => return Ok(done),
                Read::Waiting((waiting, retry)) => {
                    project = retry;
                    drop(waiting.lock().await);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use skyhook::provider::{Provider, ProviderContext, ResponseStream};
    use skyhook_display::provider::{
        ProviderError, ProviderErrorKind,
        protocol::{ContextId, ModelRequest},
    };

    use super::*;
    use crate::{
        store::{
            Listed,
            tests::{harness as builder, harness_on, prepared},
        },
        tools::tests::{Fixture, bounded, capabilities},
    };

    #[test]
    fn concurrent_readers_share_a_read_without_holding_up_the_next_key() {
        let cache = Cached::default();
        let get = |key| cache.get(&key, |_| Ok::<_, ()>("next")).unwrap();
        let mut next = None;
        let first = cache
            .get(&1, |_| {
                assert!(matches!(get(1), Read::Waiting(_)));
                next = Some(get(2));
                Ok::<_, ()>("first")
            })
            .unwrap();
        assert!(matches!(first, Read::Ready(value) if *value == "first"));
        let (Some(Read::Ready(next)), Read::Ready(current)) = (next, get(2)) else {
            panic!("the second read completes independently");
        };
        assert!(Arc::ptr_eq(&next, &current));
    }

    #[test]
    fn a_waiter_retries_an_unfinished_read() {
        let cache = Cached::default();
        let retry = || cache.get(&1, |_| Ok::<_, ()>("retry")).unwrap();
        assert!(
            cache
                .get(&1, |_| {
                    assert!(matches!(retry(), Read::Waiting(_)));
                    Err(())
                })
                .is_err()
        );
        assert!(matches!(retry(), Read::Ready(value) if *value == "retry"));
    }

    /// `opening` in `workspace`, where the fixtures' harnesses also keep their sessions.
    fn context<'a>(workspace: &'a Path, opening: Opening<'a>) -> SessionContext<'a> {
        SessionContext {
            sessions: workspace,
            opening,
        }
    }

    /// A session of `factory`'s opened as `opening` on `harness`, which keeps its sessions
    /// in `workspace`: a new one set up as a front end's `Begin` sets it up.
    async fn open(
        factory: &dyn skyhook::product::SessionFactory,
        harness: skyhook::agent::HarnessConfig,
        workspace: &Path,
        opening: Opening<'_>,
    ) -> (SessionHandle, Arc<dyn SessionExtension>) {
        let context = context(workspace, opening);
        let (harness, extension) = prepared(factory, harness, context).await;
        let session = match opening {
            Opening::New(_) => harness
                .new_session(SessionId::generate().unwrap())
                .await
                .unwrap(),
            Opening::Resume(id) => harness.resume_session(id).await.unwrap(),
        };
        if let Opening::New(_) = opening {
            extension.opened(&session, context).await.unwrap();
        }
        (session, extension)
    }

    /// The extension over a session of this product, with nothing read yet.
    fn host() -> ResearchSession {
        ResearchSession {
            options: RunOptions::default(),
            workable: crate::store::tests::workable(),
            artifacts: Default::default(),
            facts: Arc::default(),
            page: Mutex::default(),
            opened: research_view::Opened::now(),
            quiet: Default::default(),
        }
    }

    /// What a launch chooses fills another host's scope form as that host would make the
    /// form from those choices; what it leaves unchosen keeps the host's value.
    #[test]
    fn a_launchs_choices_fill_another_hosts_form() {
        let hosts = RunOptions::default();
        let mut form = ScopeField::form(&hosts, "Analyze.".to_owned());
        let workers = std::num::NonZeroU16::new(6).unwrap();
        let launch = RunRequest {
            shortlist: None,
            workers: Some(workers),
        };
        ScopeField::fill(&mut form, &launch);
        let chosen = RunOptions { workers, ..hosts };
        assert_eq!(form, ScopeField::form(&chosen, "Analyze.".to_owned()));
    }

    /// A provider that records each request and refuses it.
    #[derive(Clone, Default)]
    struct Recording(Arc<std::sync::Mutex<Vec<ModelRequest>>>);
    impl Provider for Recording {
        fn open_context(&self, _: ContextId) -> Result<Box<dyn ProviderContext>, ProviderError> {
            Ok(Box::new(self.clone()))
        }
    }
    impl ProviderContext for Recording {
        fn invoke(&mut self, request: ModelRequest) -> ResponseStream {
            self.0.lock().unwrap().push(request);
            let refused = ProviderErrorKind::Authentication.error("recorded");
            Box::pin(futures_util::stream::iter([Err(refused)]))
        }
    }

    /// A root launched as the terminal launches it, from the product's configuration,
    /// schedules the run and writes its reports out, from its own tool surface and from a
    /// script it runs, new and reopened.
    /// A session blocking what some of its modes cannot work without offers exactly the
    /// modes that can still work, warning of each it leaves out.
    #[tokio::test]
    async fn a_blocked_session_offers_exactly_the_modes_that_can_work() {
        use skyhook::config::Config;
        use skyhook::product::Product;
        use skyhook_display::tool::policy::{Capability::*, CapabilitySet};
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let live = crate::capabilities::SecurityCapability::Live.capability();
        let all = Vec::from_iter(crate::modes::modes().into_keys());
        let unlive = ["environment", "poc"];
        let unrun = ["probe", "environment", "poc"];
        for (blocked, dropped) in [
            (vec![], &[][..]),
            (vec![Mcp], &[]),
            (vec![Exec], &[]),
            (vec![Network], &[]),
            (vec![live.clone()], &unlive),
            (vec![live.clone(), Network], &unlive),
            (vec![Exec, live.clone()], &unrun),
            (vec![Exec, Network], &unrun),
        ] {
            let new = context(workspace, Opening::New(None));
            let mut config = Config::from_yaml("{}").unwrap();
            let (settings, launch) = Default::default();
            let configured = crate::product::Security.configure(&mut config, settings, launch, new);
            let factory = configured.await.unwrap().factory;
            let blocked = CapabilitySet::from_iter(blocked);
            config.block(&blocked.clone().try_into().unwrap());
            let mut harness = builder(workspace);
            let default = config.default_mode.clone();
            harness.modes = skyhook::agent::Modes::of(config.modes.clone(), default);
            factory.prepare(&mut harness, new).await.unwrap();
            let kept = all.iter().filter(|name| !dropped.contains(&name.as_str()));
            let offered = Vec::from_iter(harness.modes.modes.keys());
            assert_eq!(offered, Vec::from_iter(kept), "{blocked:?}");
            assert_eq!(
                harness.warnings.len(),
                dropped.len(),
                "{:?}",
                harness.warnings
            );
        }
    }

    #[tokio::test]
    async fn the_launched_root_coordinates_the_run() {
        use skyhook::config::Config;
        use skyhook::product::Product;
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let mut config = Config::from_yaml("{}").unwrap();
        let new = context(workspace, Opening::New(None));
        let (settings, launch) = Default::default();
        let configured = crate::product::Security.configure(&mut config, settings, launch, new);
        let factory = configured.await.unwrap().factory;
        let requests = Recording::default();
        let mut reopened = None;
        for _ in 0..2 {
            let opening = reopened.map_or(Opening::New(None), Opening::Resume);
            let context = context(workspace, opening);
            let mut harness = harness_on(workspace, Arc::new(requests.clone()));
            let default = config.default_mode.clone();
            harness.modes = skyhook::agent::Modes::of(config.modes.clone(), default);
            let (harness, extension) = prepared(&*factory, harness, context).await;
            let session = match reopened {
                None => harness
                    .new_session(SessionId::generate().unwrap())
                    .await
                    .unwrap(),
                Some(id) => harness.resume_session(id).await.unwrap(),
            };
            if reopened.is_none() {
                extension.opened(&session, context).await.unwrap();
            }
            assert!(session.prompt("start").await.is_err());
            // Its state names the run's artifacts where its root keeps them.
            let artifacts = workspace.join(files::artifacts(session.id()));
            let named = format!("artifacts: {}", artifacts.display());
            let state = requests.0.lock().unwrap().last().unwrap().context.clone();
            let state = serde_json::to_string(&state).unwrap();
            assert!(state.contains(&named), "{state}");
            let offered = |tool: &str| {
                let requests = requests.0.lock().unwrap();
                let tools = &requests.last().unwrap().tools;
                tools.iter().any(|offered| offered.name == tool)
            };
            assert!(offered("research_startable"));
            assert!(offered("research_generate"));
            let script = session.run_script(
                "return [await tool.research_startable({limit: 1}), await tool.research_generate()].map(r => r.error);",
            );
            assert_eq!(
                script.await.unwrap().value["value"],
                serde_json::json!([null, null])
            );
            reopened = Some(session.id());
            session.shutdown().await.unwrap();
            session.close().await.unwrap();
        }
    }

    /// A child is told, as a host event, of the root's change to the work its job began, past
    /// its cursor once.
    #[tokio::test]
    async fn a_child_is_told_of_changes_to_its_begun_work() {
        let (fixture, files) = Fixture::with_files(capabilities([]), builder).await;
        let session = &fixture.session;
        let store = Store::of_session(session.store().extension()).unwrap();
        let root = session.root_agent().clone();
        let worker = store.clone();
        let (child, path) = tokio::task::spawn_blocking(move || {
            use crate::store::tests::{begun, component, path, text};
            let decoder = component(&worker, &root, "decoder");
            let stream = path(&worker, &root, "stream", &[decoder]);
            let (child, _, _) = begun(&worker, &crate::store::Begin::Sweep(Listed::of([stream])));
            let renamed =
                crate::store::Upsert::Edit(crate::store::NodeEdit::Path(crate::store::PathEdit {
                    id: stream,
                    title: None,
                    body: Some(text("socket to inflate")),
                    ahead: None,
                    steps: None,
                }));
            worker.upsert(&root, &renamed).unwrap();
            (child, stream)
        })
        .await
        .unwrap();
        let research = HostSession {
            tables: session.store().extension().unwrap(),
            root: &files,
        };
        let host = host();
        let told = host.events(research, &child, None).await.unwrap().unwrap();
        assert_eq!(
            serde_json::Value::Object(told.view.fields().clone()),
            serde_json::json!({"research_changes": [{"phase": "sweep", "node": path,
                "title": "stream", "count": 1, "latest": i64::from(told.through), "kinds": ["edited"],
                "recent": [{"id": i64::from(told.through), "kind": "edited",
                    "nodes": [{"node": path, "title": "stream", "effect": "changed"}]}]}]})
        );
        assert!(
            host.events(research, &child, Some(told.through))
                .await
                .unwrap()
                .is_none()
        );
        let unknown = HostCursor::try_from(0).unwrap();
        assert!(
            host.events(research, &child, Some(unknown)).await.is_err(),
            "a cursor the store cannot read fails rather than reads as nothing"
        );
        // The child stands in for a launch the journal never recorded, which shutdown trips on.
        let _ = session.shutdown().await;
    }

    /// A reopened run's scope shows the options it started with, not this launch's. A session
    /// whose setup an interruption left undone shows this launch's, and is set up under them
    /// as it next runs.
    #[tokio::test]
    async fn a_reopened_run_keeps_its_options() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let workers = std::num::NonZeroU16::new(3).unwrap();
        let threshold = Severity::Medium;
        let started = ResearchFactory(RunOptions { workers, threshold });
        let (session, _) = open(&started, builder(workspace), workspace, Opening::New(None)).await;
        let id = session.id();
        session.shutdown().await.unwrap();
        session.close().await.unwrap();

        let launch = ResearchFactory(RunOptions::default());
        let (viewed, extension) =
            open(&launch, builder(workspace), workspace, Opening::Resume(id)).await;
        // The terminal reads the scope as it opens the session.
        let scope = extension.scope(&viewed).await.unwrap().unwrap();
        let shown = (scope.fields.iter()).map(|field| match &field.kind {
            FieldKind::Choice(choice) => choice.options()[choice.selected()].clone(),
            FieldKind::Integer { value, .. } => value.to_string(),
        });
        assert_eq!(
            shown.collect::<Vec<_>>(),
            [threshold.to_string(), workers.to_string()]
        );
        viewed.shutdown().await.unwrap();
        viewed.close().await.unwrap();

        // A session created without its run is set up when it next runs.
        let new = context(workspace, Opening::New(None));
        let (unset, _) = prepared(&launch, builder(workspace), new).await;
        let unset = unset
            .new_session(SessionId::generate().unwrap())
            .await
            .unwrap();
        let id = unset.id();
        unset.shutdown().await.unwrap();
        unset.close().await.unwrap();
        let (recovered, extension) =
            open(&launch, builder(workspace), workspace, Opening::Resume(id)).await;
        // Until then it shows the options this launch starts it under.
        let scope = extension.scope(&recovered).await.unwrap();
        assert_eq!(
            scope,
            Some(ScopeField::form(&RunOptions::default(), String::new()))
        );
        let store = Store::of_session(recovered.store().extension()).unwrap();
        recovered.set_title("run it".to_owned()).await.unwrap();
        assert!(store.started().unwrap().is_some());
        recovered.shutdown().await.unwrap();
        recovered.close().await.unwrap();
    }

    /// What a run owes is what it could work as it last ran: a run reopened under a
    /// changed configuration records what that launch can work as it activates, and one
    /// whose root was deleted, which never runs again, keeps what it recorded, whatever
    /// calls its product's setup.
    #[tokio::test]
    async fn a_run_records_what_it_can_work_only_as_it_runs() {
        use skyhook::config::Config;
        use skyhook::product::Product;
        use skyhook_display::tool::policy::{Capability, CapabilitySet};
        #[derive(Debug)]
        struct Deleted;
        impl std::fmt::Display for Deleted {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("deleted")
            }
        }
        impl std::error::Error for Deleted {}
        impl skyhook::remote::Reason for Deleted {}
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path();
        let owed = |session: &SessionHandle| {
            let store = Store::of_session(session.store().extension()).unwrap();
            let count = |db: &skyhook::db::Db, table: &str| -> crate::store::Result<i64> {
                let sql = format!("SELECT count(*) FROM {table}");
                let row = db.query_row_as(sql, Vec::new(), |row| {
                    Ok::<_, crate::store::Error>(row.get::<i64>(0)?)
                })?;
                Ok(row.unwrap())
            };
            let read = |db: &_| Ok((count(db, "run_phase")?, count(db, "run_probe")?));
            store.read(read).unwrap()
        };
        // A block stands in for any change to what the configuration gives the modes.
        let launched = async |opening: Opening<'_>, blocked: Vec<Capability>, root| {
            let mut config = Config::from_yaml("{}").unwrap();
            let (settings, launch) = Default::default();
            let context = context(workspace, opening);
            let configured =
                crate::product::Security.configure(&mut config, settings, launch, context);
            let factory = configured.await.unwrap().factory;
            config.block(&CapabilitySet::from_iter(blocked).try_into().unwrap());
            let default = config.default_mode.clone();
            let mut harness = builder(workspace);
            harness.root = root;
            harness.modes = skyhook::agent::Modes::of(config.modes.clone(), default);
            open(&*factory, harness, workspace, opening).await
        };
        let closed = async |session: SessionHandle| {
            session.shutdown().await.unwrap();
            session.close().await.unwrap();
        };
        let local = || skyhook::agent::Root::Local(workspace.into());
        let (created, _) = launched(Opening::New(None), vec![], local()).await;
        let (id, unblocked) = (created.id(), owed(&created));
        closed(created).await;

        let opening = Opening::Resume(id);
        let (reopened, _) = launched(opening, vec![Capability::Exec], local()).await;
        reopened.set_title("run it".to_owned()).await.unwrap();
        let blocked = owed(&reopened);
        assert_ne!(blocked, unblocked);
        closed(reopened).await;

        let gone = skyhook::agent::Root::Gone(Deleted.into());
        let (read, extension) = launched(opening, vec![], gone).await;
        let _ = extension.opened(&read, context(workspace, opening)).await;
        assert_eq!(owed(&read), blocked);
        closed(read).await;
    }

    /// A provider whose requests wait until the test lets them fail, telling it each began.
    #[derive(Clone)]
    struct Gated {
        invoked: Arc<tokio::sync::Notify>,
        gate: Arc<tokio::sync::Semaphore>,
    }
    impl Provider for Gated {
        fn open_context(&self, _: ContextId) -> Result<Box<dyn ProviderContext>, ProviderError> {
            Ok(Box::new(self.clone()))
        }
    }
    impl ProviderContext for Gated {
        fn invoke(&mut self, _: ModelRequest) -> ResponseStream {
            self.invoked.notify_one();
            let gate = self.gate.clone();
            Box::pin(futures_util::stream::once(async move {
                let _closed = gate.acquire().await;
                Err(ProviderErrorKind::Authentication.error("released"))
            }))
        }
    }

    /// Changing what is open gives the same page as a fresh read, even when a write
    /// changed a section the viewer left alone.
    #[tokio::test]
    async fn changing_disclosure_matches_a_fresh_page() {
        use crate::store::tests::component;
        use skyhook_display::product::page::{RecordKey, SectionKey, Toggle};

        let fixture = Fixture::built(capabilities([]), Default::default(), builder).await;
        let session = &fixture.session;
        let host = host();
        let store = Store::of_session(session.store().extension()).unwrap();
        let root = session.root_agent();
        let id = component(&store, root, "decoder");
        let check = async |open: &Disclosed| {
            let page = host
                .refresh(0, session.clone(), open.clone())
                .await
                .unwrap();
            let fresh = store
                .run_state()
                .unwrap()
                .page(&store, open, Some(host.opened))
                .unwrap();
            assert_eq!(*page, fresh);
            let again = host
                .refresh(0, session.clone(), open.clone())
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&page, &again));
        };
        const COMPONENTS: SectionKey = SectionKey::new("components");
        let mut open = Disclosed::default();
        open.apply(&Toggle::Section(COMPONENTS));
        check(&open).await;
        open.apply(&Toggle::Record(COMPONENTS, RecordKey(id.to_string())));
        check(&open).await;
        let paths = Toggle::Section(SectionKey::new("paths"));
        open.apply(&paths);
        check(&open).await;
        component(&store, root, "parser");
        open.apply(&paths);
        check(&open).await;
        session.shutdown().await.unwrap();
        session.close().await.unwrap();
    }

    /// Only the root's state carries the run, a child's is a plain agent's, and its plan line and
    /// the Research page follow a task's job ending, which the journal records with no research
    /// write, while what they are cached under stands through any other job's run.
    #[tokio::test]
    async fn a_job_ending_moves_the_cached_state_and_page() {
        use skyhook_display::product::page::Block;
        let provider = Gated {
            invoked: Arc::default(),
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let children = Arc::new(provider.clone());
        let harness = |root: &Path| harness_on(root, children);
        let agents = capabilities([skyhook_display::tool::policy::Capability::Agents]);
        let (fixture, files) = Fixture::with_files(agents, harness).await;
        let session = &fixture.session;
        let host = host();
        let store = Store::of_session(session.store().extension()).unwrap();
        let root = session.root_agent().clone();
        let decoder = crate::store::tests::component(&store, &root, "decoder");
        let stream = crate::store::tests::path(&store, &root, "stream", &[decoder]);
        let research = HostSession {
            tables: session.store().extension().unwrap(),
            root: &files,
        };
        let state = host.state(research, &root).await.unwrap();
        assert!(
            state
                .as_str()
                .starts_with(&format!("run: {}\n", session.id()))
        );
        assert!(host.state(research, &root.child(1)).await.is_none());
        let plan = async || {
            let state = host.state(research, &root).await.unwrap();
            let line = state
                .as_str()
                .lines()
                .find(|line| line.starts_with("plan: "));
            line.unwrap().to_owned()
        };
        // The Tasks panel's running sweeps.
        let running = async || {
            let open = Disclosed::default();
            let page = host
                .refresh(0, session.clone(), open.clone())
                .await
                .unwrap();
            let fresh = store
                .run_state()
                .unwrap()
                .page(&store, &open, Some(host.opened))
                .unwrap();
            assert_eq!(*page, fresh);
            let tasks = (page.blocks.iter())
                .find_map(|block| match block {
                    Block::Panels(panels) => panels.iter().find(|panel| panel.title == "Tasks"),
                    _ => None,
                })
                .unwrap();
            let sweep = tasks.rows.iter().find(|row| row.label == "sweep").unwrap();
            sweep.values[0].text.clone()
        };
        let mark = async || {
            host.project(store.clone(), |_, mark, _| Ok(mark))
                .await
                .unwrap()
        };
        let before = mark().await;
        session.run_script("return 1;").await.unwrap();
        assert!(mark().await == before);
        let script = session.run_script("return (await tool.agent({prompt: 'Sweep.'})).state;");
        let working = async {
            bounded(provider.invoked.notified()).await;
            let index = store
                .read(|db| {
                    crate::store::stored(
                        db,
                        "SELECT child_index FROM agent WHERE owner_job IS NOT NULL",
                        Vec::new(),
                        |row| Ok(row.get::<u32>(0)?),
                    )
                })
                .unwrap();
            let sweep = crate::store::Begin::Sweep(Listed::of([stream]));
            store.begin(&root.child(index), &sweep).unwrap();
            assert_eq!(plan().await, "plan: nothing owed; 1 running");
            assert_eq!(running().await, "1");
            provider.gate.close();
            store.generation()
        };
        tokio::pin!(script);
        let generation = tokio::select! {
            _ = &mut script => unreachable!("the child waits on its provider"),
            began = working => began,
        };
        let ended = bounded(script).await;
        assert_eq!(ended.unwrap().value["value"], "failed");
        assert_eq!(store.generation(), generation, "no research write");
        assert_eq!(plan().await, "plan: owed: 1 sweep");
        assert_eq!(running().await, "0");
        session.shutdown().await.unwrap();
        session.close().await.unwrap();
    }
}
