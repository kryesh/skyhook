//! The own place, for a tethered command line: a session whose root is the directory
//! a client's terminal serves, reached on that terminal's control connection. It runs
//! on the client's own machine, so the account's configuration is handed to it whole,
//! and its calls are approved by whoever attends it.

use skyhook_display::{Closure, identity::HostName};
use skyhook_link::Terminal;

use crate::{
    account::Account,
    link::{Gone, PeerId, Sought},
};

/// A client's terminal at a display connection: the account the client acts as, the
/// directory the terminal offers to root sessions in, and the product it opens.
pub(crate) struct Tethered {
    pub(crate) account: Account,
    pub(crate) client: PeerId,
    pub(crate) terminal: Terminal,
    pub(crate) root: String,
    pub(crate) product: HostName,
    pub(crate) gone: Gone,
}

impl Tethered {
    /// The root of a session `self` opens: the directory the terminal offered, on a
    /// stream that terminal's control connection opens once the server holds it, for as
    /// long as the client is enrolled; none once the terminal is gone.
    pub(super) fn root(&self) -> Result<Sought, Closure> {
        if let Some(gone) = self.gone.get() {
            return Err(*gone);
        }
        let (client, terminal, workspace) = (self.client, self.terminal, self.root.clone());
        let gone = self.gone.clone();
        Ok(Sought::Terminal {
            client,
            terminal,
            workspace,
            gone,
        })
    }

    pub(super) fn serves(&self, client: PeerId, workspace: &str) -> bool {
        self.client == client && self.root == workspace
    }
}

#[cfg(test)]
pub(super) mod tests {
    use skyhook_display::Attendance::Attended;
    use skyhook_display::tool::policy::ModeCapabilities;
    use std::{
        collections::BTreeSet,
        path::{Path, PathBuf},
    };

    use serde_json::json;
    use skyhook::display::{Sessions, Updates, Viewer};
    use skyhook_display::{
        Account, Accounted, Answer, Begin, Closure, Entry, List, Missed, Opening, Place, PlaceKind,
        Refusal as Refused, SetApprovals, Shutdown, Site, Stats, StatsList, Survey, Update,
        identity::SessionId,
        interaction::{ApprovalMode, ApprovalReply, PromptAnswer},
        product::page::{Block, Cell, Disclosed, Fact},
        remote,
        session::RuntimeEvent,
    };
    use skyhook_link::{
        Endpoint, Identity, Offer, Purpose, Refusal, Role, Sent, Tether, Unadmitted, Untethered,
        Version, WebSocket, admit, messages,
    };
    use tokio_util::task::AbortOnDropHandle;

    use crate::{
        account::tests::caller,
        config::{Named, tests::entry},
        layer::Layer,
        link::{Enrols, Whose},
        sessions::{
            machine::tests::closed,
            tests::{
                Hosted, ended, last, plain, preferences_for, prompt, provider, selection, submit,
            },
        },
        tests::{bounded, until},
    };

    /// A command line's terminal tethered to a server: its sessions, and its connector.
    pub(crate) struct Terminal {
        pub(crate) sessions: Sessions,
        control: AbortOnDropHandle<Unadmitted>,
    }

    /// The versions a terminal speaks: the root's on its streams, the display's on its
    /// display connection.
    pub(crate) const SPEAKS: (u32, u32) = (skyhook_root::VERSION, skyhook_display::wire::VERSION);

    /// The terminal of the plain product's command line `identity` tethered to
    /// `hosted`, speaking `speaks`, serving `root` in this process with no configuration
    /// file, with `cache` beside it as its user's cache directory.
    pub(crate) async fn tether(
        hosted: &Hosted,
        identity: &Identity,
        root: &Path,
        speaks: (u32, u32),
    ) -> Result<Terminal, Untethered> {
        tether_of("skyhook", hosted, identity, root, speaks).await
    }

    /// [`tether`] for the command line of `product`.
    async fn tether_of(
        product: &str,
        hosted: &Hosted,
        identity: &Identity,
        root: &Path,
        speaks: (u32, u32),
    ) -> Result<Terminal, Untethered> {
        tether_showing(product, hosted, identity, root, speaks, Default::default()).await
    }

    /// [`tether_of`], its offer showing `file` as its configuration file.
    pub(crate) async fn tether_showing(
        product: &str,
        hosted: &Hosted,
        identity: &Identity,
        root: &Path,
        speaks: (u32, u32),
        file: skyhook_config::shown::Shown,
    ) -> Result<Terminal, Untethered> {
        let (protocol, display) = speaks;
        let cache = root.with_file_name("cache");
        let tether = Tether {
            server: hosted.origin().parse().unwrap(),
            identity: Identity::from_pkcs8(&identity.to_pkcs8()).unwrap(),
            name: "laptop".to_owned(),
            root: root.display().to_string(),
            product: product.to_owned(),
            file,
            protocol,
            display,
            dial: WebSocket::default(),
            serve: move |root, stream| {
                let cache = Some(cache.clone());
                let machine = |local: skyhook_worker::local::Local| {
                    skyhook_root::Root::from(local.caching_in(cache))
                };
                skyhook_root::serve(stream, root, machine)
            },
        };
        let tethered = bounded(tether.connect()).await?;
        let display = tethered.display;
        let (incoming, outgoing) = (display.incoming, display.outgoing);
        let connected = remote::Sessions::connect(incoming, outgoing, plain());
        let (remote, (), work) = bounded(connected).await.unwrap();
        tokio::spawn(work);
        Ok(Terminal {
            sessions: Sessions::Remote(remote),
            control: tethered.control,
        })
    }

    /// A command line of `account`'s, registered with its enrolment token, as
    /// `skyhook register` does.
    pub(crate) async fn registered(hosted: &Hosted, account: &str) -> Identity {
        let holder = caller(&hosted.app.accounts, account).await;
        let rotated = hosted
            .app
            .links
            .rotate(holder.leave(), Enrols::Account(Whose::Own));
        let token = rotated.await.unwrap().reveal();
        let identity = Identity::generate();
        let enrolled = register(hosted, &identity, &token).await.unwrap();
        assert_eq!(enrolled, "laptop");
        identity
    }

    /// Enrol `identity` as a client by `token`, as `skyhook register` does: the name the
    /// server lists it by.
    async fn register(
        hosted: &Hosted,
        identity: &Identity,
        token: &str,
    ) -> Result<String, Unadmitted> {
        let server = hosted.origin().parse().unwrap();
        let endpoint = Endpoint {
            server: &server,
            purpose: Purpose::Control(Role::Client),
            protocol: skyhook_root::VERSION,
        };
        let dial = WebSocket::default();
        let admitted = admit(&dial, &endpoint, identity, "laptop", Some(token));
        Ok(bounded(admitted).await?.name.to_string())
    }

    /// A directory for a terminal to serve, as it names it, alone in a scratch directory.
    pub(crate) fn directory() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(directory.path())
            .unwrap()
            .join("work");
        std::fs::create_dir(&path).unwrap();
        (directory, path)
    }

    impl Terminal {
        /// The catalog of `product`'s sessions this terminal opens.
        async fn catalog(&self, product: &str) -> skyhook_display::DraftCatalog {
            let catalog = crate::sessions::tests::catalog(&self.sessions, product, PlaceKind::Own);
            catalog.await.unwrap()
        }

        /// The opening of a new session of `product`, rooted in this terminal's
        /// directory.
        pub(crate) async fn opening(&self, product: &str) -> Opening {
            let drafted = self.catalog(product).await;
            crate::sessions::tests::opening(&drafted, Place::Own)
        }

        /// A new session of `product`, rooted in this terminal's directory, begun.
        pub(crate) async fn open(&self, product: &str) -> Viewer {
            let opening = self.opening(product).await;
            let viewer = bounded(self.sessions.open(opening)).await.unwrap();
            bounded(viewer.call(Begin { choice: None })).await.unwrap();
            viewer
        }

        async fn resume(&self, session: SessionId) -> Result<Viewer, Refused> {
            bounded(self.sessions.open(Opening::resume(session, Attended))).await
        }
    }

    /// The next prompt the session `updates` follows asks.
    async fn asked(updates: &mut Updates) -> skyhook_display::interaction::PromptId {
        bounded(async {
            loop {
                if let Update::Event(update) = updates.recv().await.unwrap()
                    && let RuntimeEvent::Asked { prompt, .. } = update.event
                {
                    return prompt;
                }
            }
        })
        .await
    }

    /// Registering enrols a client of the token's account, listed by the name it asked
    /// for, and its key admits it by itself from then on; a wrong token enrols nothing.
    #[tokio::test]
    async fn registering_enrols_a_client_whose_kept_key_then_admits_it() {
        let hosted = Hosted::start().await;
        let refused = register(&hosted, &Identity::generate(), "wrong").await;
        assert!(
            matches!(refused, Err(Unadmitted::Refused(Refusal::Token))),
            "{refused:?}"
        );
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        bounded(terminal.sessions.call(List::newest()))
            .await
            .unwrap();
        let alice = hosted.app.accounts.named("alice").await;
        let clients = hosted.app.links.clients(&alice).await.unwrap();
        let listed: Vec<_> = clients.iter().map(|client| client.name.as_str()).collect();
        assert_eq!(listed, ["laptop"]);
    }

    /// A tethered terminal's session runs its commands in the terminal's own directory,
    /// on a model of a provider only the server's configuration defines.
    #[tokio::test]
    async fn a_tethered_session_runs_a_command_in_the_terminals_directory() {
        let mut hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let mode = ApprovalMode::Allow;
        bounded(viewer.call(SetApprovals { mode })).await.unwrap();
        let answered = prompt(&viewer, "where am I", Vec::new());
        hosted.model.asked().await;
        let command = json!({"command": ["sh", "-c", "pwd; touch made"]});
        hosted.model.calls(&[("exec", command)]);
        let results = hosted.model.asked().await.results();
        assert!(
            results[0].contains(&root.display().to_string()),
            "{results:?}"
        );
        assert!(root.join("made").is_file());
        hosted.model.says("here");
        assert_eq!(bounded(answered).await.unwrap().unwrap(), "here");
    }

    /// A viewer can select each read a script threw away, even while the script is
    /// waiting for an answer. Only the terminal can supply what lies past the head
    /// the server kept, and it supplies the original, not the file as it stands now.
    #[tokio::test]
    async fn a_tethered_scripts_discarded_reads_remain_selectable_after_reopening() {
        use skyhook_config::target::TargetRef;
        use skyhook_display::{
            Load, Outcome, Output, Scripted, StartScript, Want,
            agent::QuestionAnswer,
            job::{FilePlace, JobEnd, JobState, OutputPreview, PageUnit},
            session::Page,
        };

        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        // The files differ only past the 512 bytes the server can show by itself.
        let head = "sample!\n".repeat(64);
        let last = head.lines().count() + 1;
        let files = [("a.txt", "sample A"), ("b.txt", "sample B")];
        for (path, tail) in files {
            std::fs::write(root.join(path), format!("{head}{tail}\n")).unwrap();
        }
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let source = "await tool.read({path:'a.txt'});
                      await tool.read({path:'b.txt'});
                      await tool.search({pattern:'sample', no_ignore:true});
                      await tool.ask({header:'end', prompt:'Finish?'});"
            .to_owned();
        let Scripted { job } = bounded(viewer.call(StartScript { source })).await.unwrap();
        let prompt = asked(&mut updates).await;
        std::fs::write(root.join("a.txt"), "changed").unwrap();
        std::fs::remove_file(root.join("b.txt")).unwrap();

        let content = |id, line| Output {
            field: Some("/result/content".parse().unwrap()),
            start: Some(line),
            unit: Some(PageUnit::Lines),
            ..Output::whole(id)
        };
        let page = async |viewer: &Viewer, output: Output| {
            let saved = bounded(viewer.call(output)).await.unwrap();
            let preview = saved.view.presentation.unwrap().preview.unwrap();
            let field = preview.field().unwrap();
            let file = saved
                .files
                .iter()
                .find(|file| &file.field == field)
                .unwrap();
            assert_eq!(file.place, FilePlace::Target(TargetRef::Root));
            preview
        };
        let inspect = async |viewer: &Viewer, state| {
            let load = Load {
                agent: viewer.facts().root.clone(),
                want: Want::Roots(Page::First.into()),
                page: 10,
                list: 10,
            };
            let loaded = bounded(viewer.call(load)).await.unwrap();
            let script = loaded.jobs.iter().find(|root| root.id == job).unwrap();
            assert_eq!(script.state, state);
            let mut pages = loaded.children.into_iter();
            let children = pages.find(|page| page.parent == job).unwrap().jobs;
            let reads = files.map(|(path, _)| {
                let mut reads = children.iter().filter(|child| child.spec.tool == "read");
                let read = reads.find(|child| child.spec.arguments["path"] == path);
                read.unwrap().id
            });
            let search = children
                .iter()
                .find(|child| child.spec.tool == "search")
                .unwrap();
            let matches = Output {
                field: Some("/result/matches".parse().unwrap()),
                ..Output::whole(search.id)
            };
            let OutputPreview::Members(found) = page(viewer, matches).await else {
                panic!("expected the search's matches by file");
            };
            for (id, (path, expected)) in reads.into_iter().zip(files) {
                let OutputPreview::Lines(text) = page(viewer, content(id, last)).await else {
                    panic!("expected the selected read's lines");
                };
                assert_eq!(text.lines(), [expected]);
                assert_eq!(found.members[path][last - 1], format!("{last}: {expected}"));
            }
            reads
        };
        let reads = inspect(&viewer, JobState::Running).await;
        let reply = [("end".parse().unwrap(), QuestionAnswer::Text("Yes".into()))];
        let answer = PromptAnswer::Questions(reply.into());
        bounded(viewer.call(Answer { prompt, answer }))
            .await
            .unwrap();
        let ended = bounded(viewer.call(Outcome { job })).await.unwrap();
        assert_eq!(ended.end, JobEnd::Completed);
        assert_eq!(inspect(&viewer, JobState::Completed).await, reads);
        drop((updates, viewer));
        closed(&hosted, "alice", session).await;

        let web = hosted.connect("alice").await;
        let reader = bounded(web.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let why = reader.facts().read_only.as_deref().unwrap();
        let OutputPreview::Lines(first) = page(&reader, content(reads[0], 1)).await else {
            panic!("expected the head of the selected read");
        };
        assert_eq!(first.lines(), head.lines().collect::<Vec<_>>());
        let next = content(reads[0], first.next_start.unwrap());
        let refused = bounded(reader.call(next)).await.unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
        drop(reader);
        closed(&hosted, "alice", session).await;

        let reopened = terminal.resume(session).await.unwrap();
        assert_eq!(inspect(&reopened, JobState::Completed).await, reads);
    }

    /// A tethered terminal's draft is offered the modes its directory's file sets, its
    /// default among them, read through the terminal as the draft is asked; and a session
    /// it opens there gets them, and that file's targets and MCP servers, from one read.
    #[tokio::test]
    async fn a_terminals_draft_and_session_get_its_directorys_file() {
        let mut hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        std::fs::create_dir(root.join(".skyhook")).unwrap();
        let written = "default_mode: look\nmodes:\n  look: {capabilities: [read, targets]}\n\
                       targets:\n  web:\n    host: web.internal\n    transport: {ssh: {}}\n\
                       mcp:\n  docs: {transport: stdio, start_command: [skyhook-workspace-docs]}\n";
        std::fs::write(root.join(".skyhook/config.yaml"), written).unwrap();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let drafted = terminal.catalog("skyhook").await;
        assert!(drafted.catalog.modes.contains_key("look"));
        assert_eq!(drafted.default_mode.as_str(), "look");
        let viewer = terminal.open("skyhook").await;
        assert_eq!(
            super::super::tests::root_runs(&viewer).await.1.as_str(),
            "look"
        );
        let called = crate::sessions::machine::tests::called;
        let web = called(&mut hosted, &viewer, "targets", json!({"target":"web"})).await;
        assert!(web.contains("web.internal"), "{web}");
        let servers = bounded(viewer.observe()).await.unwrap().snapshot.mcp;
        assert!(servers.contains_key("docs"), "{servers:?}");
    }

    /// A tethered terminal's sessions start in the approval mode the server's layers
    /// configure, the account's over the system's, which its catalog offers.
    #[tokio::test]
    async fn a_tethered_session_starts_in_the_layered_approval_mode() {
        let hosted = Hosted::start().await;
        let set = async |account: &str, layer, key: &str, value: &str| {
            let leave = caller(&hosted.app.accounts, account).await.leave_in(layer);
            let row = crate::config::Row::Value {
                machine: None,
                key: key.parse().unwrap(),
            };
            let change = crate::config::tests::put(value);
            let changed = (hosted.app.configs).change(
                leave.unwrap(),
                layer,
                Named::Config,
                vec![(row, change)],
                Vec::new(),
            );
            changed.await
        };
        let allow = set("root", Layer::System, "default_approvals", "allow");
        allow.await.unwrap();
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let offered = terminal.catalog("skyhook").await.catalog.approvals;
        assert_eq!(offered, Some(ApprovalMode::Allow));
        let approvals = async || {
            let viewer = terminal.open("skyhook").await;
            bounded(viewer.observe())
                .await
                .unwrap()
                .snapshot
                .views
                .approvals
        };
        assert_eq!(approvals().await, Some(ApprovalMode::Allow));
        let ask = set("alice", Layer::User, "default_approvals", "ask");
        ask.await.unwrap();
        assert_eq!(approvals().await, Some(ApprovalMode::Ask));
    }

    /// A signed-in connection of a terminal's account lists the terminal's session, by
    /// the client and the directory it is rooted in. Losing the terminal's control
    /// connection, its root, stops the session though its display connection stands,
    /// another viewer told the command line left, and leaves that viewer's connection
    /// standing; the terminal is gone, so a session it resumes or creates over that
    /// display connection then ends as it opens. A terminal of the same client serving
    /// the same directory resumes it, rooted there; one serving another directory does
    /// not.
    #[tokio::test]
    async fn a_lost_terminal_stops_its_session_which_resumes_in_its_directory() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let session = viewer.facts().id;
        let web = hosted.connect("alice").await;
        let listed = bounded(web.call(List::newest())).await.unwrap().rows;
        assert_eq!(Vec::from_iter(listed.iter().map(|row| row.id)), [session]);
        let client = hosted.app.accounts.named("alice").await;
        let client = hosted.app.links.clients(&client).await.unwrap()[0].id;
        let site = Site::Client {
            client,
            name: "laptop".to_owned(),
            workspace: root.display().to_string(),
        };
        assert_eq!(listed[0].site, site);
        let guest = bounded(web.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let mut updates = bounded(guest.observe()).await.unwrap().updates;
        terminal.control.abort();
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Left));
        closed(&hosted, "alice", session).await;
        let resumed = terminal.resume(session).await.map(drop);
        let created = bounded(terminal.sessions.open(terminal.opening("skyhook").await)).await;
        for opened in [resumed, created.map(drop)] {
            assert_eq!(opened.err(), Some(Refused::Closed(Closure::Left)));
        }
        drop((viewer, terminal));
        bounded(web.call(List::newest())).await.unwrap();

        let (_elsewhere, elsewhere) = directory();
        let other = tether(&hosted, &identity, &elsewhere, SPEAKS)
            .await
            .unwrap();
        assert!(
            bounded(other.sessions.call(List::newest()))
                .await
                .unwrap()
                .rows
                .is_empty()
        );
        let refused = other.resume(session).await.err().unwrap();
        assert!(
            refused
                .to_string()
                .contains("another command line or directory"),
            "{refused}"
        );
        let again = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let listed = bounded(again.sessions.call(List::newest()))
            .await
            .unwrap()
            .rows;
        assert_eq!(Vec::from_iter(listed.iter().map(|row| row.id)), [session]);
        let resumed = again.resume(session).await.unwrap();
        bounded(resumed.call(Begin { choice: None })).await.unwrap();
        drop(guest);
    }

    /// The account can read a closed session without running it, even with the
    /// original terminal still connected. Only the terminal can reopen it to run.
    #[tokio::test]
    async fn a_closed_tethered_session_opens_for_its_account_to_read() {
        use skyhook_display::{Load, Read, Want, session::Page};
        let mut hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let session = viewer.facts().id;
        let web = hosted.connect("alice").await;
        let resume = || Opening::resume(session, Attended);
        let guest = bounded(web.open(resume())).await.unwrap();
        assert!(guest.facts().read_only.is_none());
        let answered = prompt(&guest, "hello", Vec::new());
        hosted.model.asked().await;
        hosted.model.says("hello again");
        bounded(answered).await.unwrap().unwrap();
        drop((guest, viewer));
        closed(&hosted, "alice", session).await;

        let admin = hosted.connect("root").await;
        let refused = bounded(admin.open(resume())).await.err();
        assert_eq!(refused, Some(Refused::NotYours(session)));
        let reader = bounded(web.open(resume())).await.unwrap();
        let why = reader.facts().read_only.as_deref().unwrap();
        bounded(reader.call(Begin { choice: None })).await.unwrap();
        let load = Load {
            agent: reader.facts().root.clone(),
            want: Want::Transcript(Page::Last),
            page: 10,
            list: 10,
        };
        let Read::Transcript(_, page) = bounded(reader.call(load)).await.unwrap().read else {
            panic!("expected a transcript");
        };
        assert_eq!(page.facts.answers.len(), 1);
        let refused = bounded(prompt(&reader, "again", Vec::new())).await.unwrap();
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
        let joined = terminal.resume(session).await.unwrap();
        assert_eq!(joined.facts().read_only, reader.facts().read_only);
        drop((joined, reader));
        closed(&hosted, "alice", session).await;
        let resumed = terminal.resume(session).await.unwrap();
        assert!(resumed.facts().read_only.is_none());
    }

    /// A terminal whose control connection never arrives is gone once its display
    /// connection ends: a session it resumed there ends, another viewer told the command
    /// line left.
    #[tokio::test]
    async fn a_terminal_whose_control_never_arrives_is_gone_with_its_display() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let session = viewer.facts().id;
        bounded(viewer.call(Shutdown)).await.unwrap();
        let alone = displayed(
            &hosted,
            &identity,
            &root,
            skyhook_link::Terminal::generate(),
        )
        .await;
        let resumed = bounded(alone.open(Opening::resume(session, Attended))).await;
        let web = hosted.connect("alice").await;
        let guest = bounded(web.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let mut updates = bounded(guest.observe()).await.unwrap().updates;
        drop((resumed.unwrap(), alone));
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Left));
        closed(&hosted, "alice", session).await;
    }

    /// The sessions of a display connection of `identity`'s client offering `terminal`
    /// and `root`, whose control connection never arrives.
    pub(crate) async fn displayed(
        hosted: &Hosted,
        identity: &Identity,
        root: &Path,
        terminal: skyhook_link::Terminal,
    ) -> Sessions {
        use futures_util::SinkExt as _;
        let server = hosted.origin().parse().unwrap();
        let endpoint = Endpoint {
            server: &server,
            purpose: Purpose::Display,
            protocol: skyhook_display::wire::VERSION,
        };
        let dial = WebSocket::default();
        let admitted = admit(&dial, &endpoint, identity, "laptop", None);
        let mut socket = bounded(admitted).await.unwrap().socket;
        let offer = Offer::Terminal {
            terminal,
            root: root.display().to_string(),
            product: "skyhook".to_owned(),
            file: skyhook_config::shown::Shown::default(),
        };
        let offer = skyhook_display::codec::encode(&offer).unwrap();
        socket.send(Sent::Binary(offer.into())).await.unwrap();
        let display = messages(socket);
        let connected = remote::Sessions::connect(display.incoming, display.outgoing, plain());
        let (remote, (), work) = bounded(connected).await.unwrap();
        tokio::spawn(work);
        Sessions::Remote(remote)
    }

    /// Revoking a client tells its terminal so on its control connection, drops both of
    /// its connections and stops its session, another viewer told so, and its key is
    /// refused as revoked from then on. A terminal of another version is refused with the
    /// server's, on either connection.
    #[tokio::test]
    async fn a_revoked_unknown_or_outdated_terminal_is_dropped_or_refused() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let viewer = terminal.open("skyhook").await;
        let session = viewer.facts().id;
        let web = hosted.connect("alice").await;
        let guest = bounded(web.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        let mut updates = bounded(guest.observe()).await.unwrap().updates;
        let alice = caller(&hosted.app.accounts, "alice").await;
        let clients = hosted.app.links.clients(&alice.account).await.unwrap();
        let revoking = hosted.app.links.revoke(
            alice.leave(),
            Role::Client,
            crate::link::PeerId(clients[0].id.0),
        );
        revoking.await.unwrap().await;
        let told = bounded(terminal.control).await.unwrap();
        assert!(
            matches!(told, Unadmitted::Refused(Refusal::Revoked)),
            "{told:?}"
        );
        let lost = until(async || {
            let listed = terminal.sessions.call(List::newest()).await;
            listed
                .err()
                .filter(|refusal| *refusal == Refused::KeyRevoked)
        });
        lost.await;
        assert_eq!(ended(&mut updates).await, Missed::Closed(Closure::Revoked));
        closed(&hosted, "alice", session).await;
        drop(viewer);
        let revoked = tether(&hosted, &identity, &root, SPEAKS).await;
        assert!(matches!(
            revoked,
            Err(Untethered::Control(Unadmitted::Refused(Refusal::Revoked)))
        ));

        let identity = registered(&hosted, "alice").await;
        let (protocol, display) = SPEAKS;
        let refused = |protocol| {
            let server = Version {
                link: skyhook_link::VERSION,
                protocol,
            };
            Unadmitted::Refused(Refusal::Version { server })
        };
        let outdated = tether(&hosted, &identity, &root, (protocol + 1, display)).await;
        let expected = refused(protocol).to_string();
        assert!(
            matches!(&outdated, Err(Untethered::Control(error)) if error.to_string() == expected)
        );
        let outdated = tether(&hosted, &identity, &root, (protocol, display + 1)).await;
        let expected = refused(display).to_string();
        assert!(
            matches!(&outdated, Err(Untethered::Display(error)) if error.to_string() == expected)
        );
    }

    /// A product the account's configuration cannot launch is offered still, in the kind
    /// of place it would be opened in, to its terminal as to a signed-in front end: its
    /// catalog is refused with why, alike to both, and opening it with the same reason.
    #[tokio::test]
    async fn a_product_the_configuration_cannot_launch_is_refused_with_why() {
        use crate::{
            config::{Named, Row, tests::entry},
            layer::Layer,
        };
        let hosted = Hosted::start().await;
        let (configs, tools) = (&hosted.app.configs, || {
            Named::Product("tools".parse().unwrap())
        });
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        for name in ["a", "b"] {
            let put = crate::config::tests::put(&format!("path: /bin/{name}"));
            let own = configs.change(
                alice,
                Layer::User,
                tools(),
                vec![(entry("tools", name), put)],
                Vec::new(),
            );
            own.await.unwrap();
        }
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let limit = Row::Value {
            machine: None,
            key: "limit".parse().unwrap(),
        };
        let limited = configs.change(
            root,
            Layer::System,
            tools(),
            vec![(limit, crate::config::tests::put("1"))],
            Vec::new(),
        );
        limited.await.unwrap();

        let identity = registered(&hosted, "alice").await;
        let (_root, directory) = directory();
        let terminal = tether_of("tools", &hosted, &identity, &directory, SPEAKS)
            .await
            .unwrap();
        let web = hosted.connect("alice").await;
        let catalog = crate::sessions::tests::catalog;
        let why = catalog(&terminal.sessions, "tools", PlaceKind::Own).await;
        let why = &why.err().unwrap().to_string();
        assert!(
            why.starts_with("Your configuration is refused:") && why.contains("limit"),
            "{why}"
        );
        let refused = catalog(&web, "tools", PlaceKind::Machine).await.err();
        assert_eq!(refused.unwrap().to_string(), *why);
        catalog(&web, "skyhook", PlaceKind::Machine).await.unwrap();
        let opening = Opening::New {
            product: "tools".parse().unwrap(),
            place: Place::Own,
            scope: None,
            choice: "local/m"
                .parse::<skyhook_display::provider::model::ModelRef>()
                .unwrap()
                .into(),
            mode: None,
            approvals: None,
            mcp: Default::default(),
            attendance: Attended,
            blocked: ModeCapabilities::empty(),
            message: None,
        };
        let refused = bounded(terminal.sessions.open(opening))
            .await
            .err()
            .unwrap();
        assert_eq!(refused.to_string(), *why);
    }

    /// A terminal's accounting covers the sessions it lists: those its client rooted in
    /// its directory. One rooted in another directory, or another account's in the same
    /// one, is refused as one it does not keep.
    #[tokio::test]
    async fn a_terminals_stats_cover_its_own_sessions_alone() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let theirs = registered(&hosted, "root").await;
        let ((_root, root), (_elsewhere, elsewhere)) = (directory(), directory());
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let other = tether(&hosted, &identity, &elsewhere, SPEAKS)
            .await
            .unwrap();
        let foreign = tether(&hosted, &theirs, &root, SPEAKS).await.unwrap();
        let own = terminal.open("skyhook").await;
        let unlisted = [other.open("skyhook").await, foreign.open("skyhook").await];
        let session = own.facts().id;
        let listed = bounded(terminal.sessions.call(StatsList)).await.unwrap();
        assert_eq!(
            Vec::from_iter(listed.iter().map(|stats| stats.session)),
            [session]
        );
        let stats = bounded(terminal.sessions.call(Stats { session })).await;
        let stats = stats.unwrap();
        let row = &listed[0];
        assert_eq!(row.host, stats.host);
        assert_eq!(row.started, stats.started);
        assert_eq!(row.agents, stats.totals.agents);
        assert_eq!(row.usage, stats.totals.usage);
        for viewer in &unlisted {
            let session = viewer.facts().id;
            let refused = bounded(terminal.sessions.call(Stats { session })).await;
            let refused = refused.unwrap_err().to_string();
            assert_eq!(refused, format!("No session {session} is kept here"));
        }
    }

    /// A terminal's page of a product's sessions names those of the product it lists:
    /// not its session of another product, nor one rooted in another directory.
    #[tokio::test]
    async fn a_terminals_survey_lists_its_own_sessions_of_the_product() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let ((_root, root), (_elsewhere, elsewhere)) = (directory(), directory());
        let terminal = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let terminal = terminal.await.unwrap();
        let other = tether_of("tools", &hosted, &identity, &elsewhere, SPEAKS);
        let other = other.await.unwrap();
        let plain = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let own = terminal.open("tools").await;
        let _unlisted = [plain.open("skyhook").await, other.open("tools").await];
        let survey = Survey {
            product: "tools".parse().unwrap(),
            open: Disclosed::whole(),
        };
        let page = bounded(terminal.sessions.call(survey)).await.unwrap();
        let [Block::Facts(named)] = &page.blocks[..] else {
            panic!("the page names its sessions: {page:?}");
        };
        let own = Fact {
            label: "session".to_owned(),
            value: Cell::from(own.facts().id.to_string()).into(),
        };
        assert_eq!(*named, [own]);
    }

    /// What a product warns of the settings it is configured with is shown to its
    /// sessions' viewers, with the session's own warnings.
    #[tokio::test]
    async fn a_products_configuration_warnings_reach_its_sessions_viewers() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let terminal = terminal.await.unwrap();
        let viewer = terminal.open("tools").await;
        let warnings = bounded(viewer.observe()).await.unwrap().snapshot.warnings;
        let unnamed = crate::config::tests::UNNAMED;
        assert!(
            warnings.iter().any(|warning| warning == unnamed),
            "{warnings:?}"
        );
    }

    /// A terminal lists and resumes its own product's sessions alone: another product's
    /// terminal of the same client in the same directory lists none of them and is
    /// refused one it names, as of the product that made it. A signed-in front end of
    /// the account lists every product's.
    #[tokio::test]
    async fn a_terminal_lists_and_resumes_its_own_products_sessions_alone() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let plain = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let tools = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let tools = tools.await.unwrap();
        let own = plain.open("skyhook").await.facts().id;
        let theirs = tools.open("tools").await.facts().id;
        let listed = async |sessions: &Sessions| {
            let listed = bounded(sessions.call(List::newest())).await.unwrap().rows;
            BTreeSet::from_iter(listed.iter().map(|row| row.id))
        };
        assert_eq!(listed(&plain.sessions).await, BTreeSet::from([own]));
        assert_eq!(listed(&tools.sessions).await, BTreeSet::from([theirs]));
        let refused = plain.resume(theirs).await.err().unwrap();
        assert_eq!(refused.to_string(), "unsupported session of tools");
        let web = hosted.connect("alice").await;
        assert_eq!(listed(&web).await, BTreeSet::from([own, theirs]));
    }

    #[tokio::test]
    async fn a_terminal_remembers_only_its_products_selection_in_its_own_directory() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let ((_root, root), (_other, other)) = (directory(), directory());
        let plain = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let tools = tether_of("tools", &hosted, &identity, &root, SPEAKS)
            .await
            .unwrap();
        let elsewhere = tether(&hosted, &identity, &other, SPEAKS).await.unwrap();
        let viewer = plain.open("skyhook").await;
        hosted.model.says("ok");
        let read = preferences_for("skyhook", Place::Own);
        submit(&viewer, &plain.sessions, read.clone()).await;
        let wrong = last(&tools.sessions, read).await;
        assert!(matches!(wrong, Err(Refused::NotOffered { .. })));
        for (terminal, product) in [(&tools, "tools"), (&elsewhere, "skyhook")] {
            let request = preferences_for(product, Place::Own);
            assert_eq!(last(&terminal.sessions, request).await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn a_batch_session_uses_the_configured_mode_and_leaves_the_terminals_choice_alone() {
        use skyhook_display::{Attendance::Batch, Draft, DraftPlace};

        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let sessions = &terminal.sessions;
        let viewer = terminal.open("skyhook").await;
        hosted.model.says("ok");
        let read = preferences_for("skyhook", Place::Own);
        let prior = submit(&viewer, sessions, read.clone()).await;

        std::fs::create_dir(root.join(".skyhook")).unwrap();
        let written = "default_mode: look\nmodes:\n  look: {capabilities: [read]}\n";
        std::fs::write(root.join(".skyhook/config.yaml"), written).unwrap();
        let draft = Draft {
            product: "skyhook".parse().unwrap(),
            place: DraftPlace::Own,
            attendance: Batch,
            blocked: ModeCapabilities::empty(),
        };
        let catalog = bounded(sessions.catalog(draft)).await.unwrap();
        assert_eq!(catalog.default_mode.as_str(), "look");
        let mut opening = crate::sessions::tests::opening(&catalog, Place::Own);
        if let Opening::New {
            attendance,
            message,
            ..
        } = &mut opening
        {
            *attendance = Batch;
            *message = Some(skyhook_display::FirstMessage {
                text: "batch".into(),
                attachments: vec![],
            });
        }
        hosted.model.says("ok");
        let batch = bounded(sessions.open(opening)).await.unwrap();
        assert_eq!(selection(&batch).await.mode.as_str(), "look");
        crate::sessions::listed::tests::settled(&hosted).await;
        assert_eq!(last(sessions, read).await.unwrap(), Some(prior));
    }

    /// A terminal joins an open session only as it would resume it closed: not another
    /// product's, a chat among them, nor one rooted in another directory, though each is open.
    /// The same client's terminal in the same directory joins its session, and a
    /// signed-in front end joins it too: the terminal that opened it alone launched it.
    #[tokio::test]
    async fn a_terminal_joins_an_open_session_only_as_it_would_resume_it() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let ((_root, root), (_other, other)) = (directory(), directory());
        let plain = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let twin = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let tools = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let tools = tools.await.unwrap();
        let elsewhere = tether(&hosted, &identity, &other, SPEAKS).await.unwrap();
        let own = plain.open("skyhook").await;
        let session = own.facts().id;
        let web = hosted.connect("alice").await;
        let chat = crate::sessions::tests::chat(&web, None).await;
        let refused = [
            (&tools, session, "unsupported session of skyhook"),
            (&elsewhere, session, "on another command line or directory"),
            (
                &plain,
                chat.facts().id,
                "unsupported session of skyhook-chat",
            ),
        ];
        for (terminal, session, why) in refused {
            let refusal = terminal.resume(session).await.err().unwrap();
            assert!(refusal.to_string().contains(why), "{refusal:?}");
        }
        assert_eq!(own.entry(), Entry::Launched);
        let twin = twin.resume(session).await.unwrap();
        let joined = bounded(web.open(Opening::resume(session, Attended)))
            .await
            .unwrap();
        for joined in [twin, joined] {
            assert_eq!(
                (joined.facts().id, joined.entry()),
                (session, Entry::Joined)
            );
        }
    }

    /// A session open with a prompt pending is joined and answered after its account's
    /// configuration stops launching its product, since joining launches nothing; once
    /// it is closed, resuming it is refused with the configuration's reason.
    #[tokio::test]
    async fn an_open_session_is_joined_though_its_product_no_longer_launches() {
        let mut hosted = Hosted::start().await;
        let tools = || Named::Product("tools".parse().unwrap());
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        for name in ["a", "b"] {
            let put = crate::config::tests::put(&format!("path: /bin/{name}"));
            let own = hosted.app.configs.change(
                alice,
                Layer::User,
                tools(),
                vec![(entry("tools", name), put)],
                Vec::new(),
            );
            own.await.unwrap();
        }
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let terminal = terminal.await.unwrap();
        let viewer = terminal.open("tools").await;
        let session = viewer.facts().id;
        let mut updates = bounded(viewer.observe()).await.unwrap().updates;
        let answered = prompt(&viewer, "fetch it", Vec::new());
        hosted.model.asked().await;
        hosted
            .model
            .calls(&[("fetch", json!({"url": "http://127.0.0.1:1/"}))]);
        let asking = asked(&mut updates).await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let limit = crate::config::Row::Value {
            machine: None,
            key: "limit".parse().unwrap(),
        };
        let limited = hosted.app.configs.change(
            admin,
            Layer::System,
            tools(),
            vec![(limit, crate::config::tests::put("1"))],
            Vec::new(),
        );
        limited.await.unwrap();

        let twin = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let twin = twin.await.unwrap();
        let catalog = crate::sessions::tests::catalog(&twin.sessions, "tools", PlaceKind::Own);
        assert!(catalog.await.is_err());
        let guest = twin.resume(session).await.unwrap();
        let observed = bounded(guest.observe()).await.unwrap();
        assert!(observed.snapshot.views.prompts.contains_key(&asking));
        let answer = PromptAnswer::Approval(ApprovalReply::Deny { reason: None });
        let answering = guest.call(Answer {
            prompt: asking,
            answer,
        });
        bounded(answering).await.unwrap();
        hosted.model.asked().await;
        hosted.model.says("as you wish");
        bounded(answered).await.unwrap().unwrap();
        drop((viewer, updates, guest, observed, terminal));
        closed(&hosted, "alice", session).await;
        let refused = twin.resume(session).await.err().unwrap();
        assert!(
            refused
                .to_string()
                .starts_with("Your configuration is refused:"),
            "{refused:?}"
        );
    }

    /// A terminal is offered its own product's sessions alone, in its own place.
    #[tokio::test]
    async fn a_terminal_is_offered_its_own_product_alone() {
        let hosted = Hosted::start().await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let tools = tether_of("tools", &hosted, &identity, &root, SPEAKS);
        let tools = tools.await.unwrap();
        let offered = tools.sessions.offered();
        let offered = offered.iter();
        let offered = offered.map(|offered| (offered.profile.host.as_str(), offered.place));
        assert_eq!(Vec::from_iter(offered), [("tools", PlaceKind::Own)]);
    }

    /// A terminal is shown the configuration a new session launches with, defaults
    /// included: each of its account's own entries whole, a credential written as its
    /// value read as set, each entry of the system's as an account reads it and each value
    /// of the system's by its name alone, so no address or credential of the system's
    /// reaches it; and the modes and targets its directory's file gives, whole in place of
    /// the system's of their names, a credential there read as set too.
    #[tokio::test]
    async fn a_terminals_configuration_shows_its_own_entries_and_what_its_sessions_run_with() {
        let hosted = Hosted::start().await;
        let marker = "system-credential-7f3a";
        let shared = provider("compatible", "http://127.0.0.1:1/shared");
        let shared = format!("{shared}api_key: {marker}\n");
        hosted
            .put("root", Layer::System, "providers", "shared", &shared)
            .await;
        let admin = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let depth = crate::config::Row::Value {
            machine: None,
            key: "max_child_depth".parse().unwrap(),
        };
        let deep = crate::config::tests::put("2");
        let default = crate::config::Row::Value {
            machine: None,
            key: "default_mode".parse().unwrap(),
        };
        let general = crate::config::tests::put("general");
        let changed = (hosted.app.configs).change(
            admin,
            Layer::System,
            Named::Config,
            vec![(depth, deep), (default, general)],
            Vec::new(),
        );
        changed.await.unwrap();
        let look = "{capabilities: [read]}";
        hosted
            .put("root", Layer::System, "modes", "look", look)
            .await;
        let own = provider("compatible", "http://127.0.0.1:1/own") + "api_key: own-key\n";
        hosted
            .put("alice", Layer::User, "providers", "mine", &own)
            .await;
        let target = "{host: box, transport: {ssh: {user: me, password: own-pass}}}";
        hosted
            .put("alice", Layer::User, "targets", "box", target)
            .await;
        let server = "{transport: streamable_http, url: 'http://127.0.0.1:1/mcp', \
                      headers: {authorization: own-header}}";
        hosted
            .put("alice", Layer::User, "mcp", "search", server)
            .await;
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        std::fs::create_dir(root.join(".skyhook")).unwrap();
        let written = "default_mode: look\nmodes:\n  look: {capabilities: [read], instructions: \
                       Look closely.}\ntargets:\n  web:\n    host: web.internal\n    \
                       transport: {ssh: {user: me, password: ws-pass}}\n";
        std::fs::write(root.join(".skyhook/config.yaml"), written).unwrap();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let asked = Account::Configuration {
            product: "skyhook".parse().unwrap(),
            workspace: None,
        };
        let composed = bounded(terminal.sessions.call(asked)).await.unwrap();
        let Accounted::Configuration {
            document: composed, ..
        } = composed
        else {
            panic!("the configuration is answered with itself: {composed:?}");
        };
        assert!(!composed.contains(marker), "{composed}");
        let composed: serde_json::Value = skyhook_config::yaml::from_str(&composed).unwrap();
        let providers = &composed["providers"];
        let models = json!({"models": {"m": {"served": "x", "context": 128000, "images": true}}});
        let models = json!({ "provider": models });
        assert_eq!(providers["shared"], models);
        assert!(
            !composed.to_string().contains("127.0.0.1:1/shared"),
            "{composed}"
        );
        let text = serde_json::to_string(&composed).unwrap();
        for value in ["own-key", "own-pass", "own-header", "ws-pass"] {
            assert!(!text.contains(value), "{text}");
        }
        let kept = skyhook_base::decode::kept_secret();
        assert_eq!(providers["mine"]["api_key"], kept);
        assert_eq!(providers["mine"]["base_url"], "http://127.0.0.1:1/own");
        assert_eq!(composed["max_child_depth"], json!(null));
        assert!(
            composed["modes"]["general"]["capabilities"].is_array(),
            "{composed}"
        );
        assert_eq!(composed["default_mode"], "look", "{composed}");
        let look = &composed["modes"]["look"]["instructions"];
        assert_eq!(look, "Look closely.", "{composed}");
        let web = &composed["targets"]["web"];
        assert_eq!(web["host"], "web.internal");
        assert_eq!(web["transport"]["ssh"]["password"], kept);
    }

    /// A terminal is shown the skills the server holds for its account: the system's,
    /// and over them the account's own, one of a name in place of the system's, each
    /// named by the layer that holds it, and what could not be read by its place in that
    /// layer; nothing of it names a path on the server.
    #[tokio::test]
    async fn a_terminal_is_shown_the_systems_skills_beneath_its_accounts() {
        let hosted = Hosted::start().await;
        let system = hosted.data.join("skills");
        crate::skills::tests::placed(&system, "kit", "---\ndescription: The kit\n---\nUse it.");
        crate::skills::tests::placed(&system, "both", "---\ndescription: System's\n---\n.");
        let alice = hosted.app.accounts.named("alice").await.id;
        let own = hosted.app.layers.skills(Layer::User, alice);
        crate::skills::tests::placed(&own, "both", "---\ndescription: Alice's\n---\n.");
        crate::skills::tests::placed(&own, "broken", "---\ndescription: [unterminated\n---\n");
        let identity = registered(&hosted, "alice").await;
        let (_root, root) = directory();
        let terminal = tether(&hosted, &identity, &root, SPEAKS).await.unwrap();
        let described = bounded(terminal.sessions.call(Account::Skills))
            .await
            .unwrap();
        let Accounted::Skills(described) = described else {
            panic!("skills are answered described: {described:?}");
        };
        let named = Vec::from_iter(described.skills.keys().map(String::as_str));
        assert_eq!(named, ["both", "kit"]);
        let both = &described.skills["both"];
        assert!(
            both.contains("source: your account's skills on the server"),
            "{both}"
        );
        assert!(both.contains("description: Alice's"), "{both}");
        let kit = &described.skills["kit"];
        assert!(kit.contains("source: the server's system skills"), "{kit}");
        let [error] = &described.errors[..] else {
            panic!("the broken skill is told of: {:?}", described.errors);
        };
        let error = error.as_str();
        assert!(
            error.starts_with("your account's skills on the server: broken/SKILL.md: "),
            "{error}"
        );
        let data = std::fs::canonicalize(&hosted.data).unwrap();
        for data in [&hosted.data, &data] {
            assert!(!format!("{described:?}").contains(data.to_str().unwrap()));
        }
    }
}
