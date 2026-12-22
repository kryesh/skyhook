//! The persona and research modes' instructions: templates the library renders for each
//! agent, from its context.

use std::sync::LazyLock;

use skyhook::prompts::{Prompts, Source, Templates};

const SOURCES: [(&str, Source); 30] = skyhook::templates!["security":
    Template "persona.md",
    Template "orchestrate.md",
    Template "target.md",
    Template "inventory.md",
    Template "entries.md",
    Template "entries-rules.md",
    Template "sweep.md",
    Template "sweep-part.md",
    Template "check.md",
    Template "probe.md",
    Template "question.md",
    Template "settle.md",
    Template "chain.md",
    Template "validate.md",
    Template "trace.md",
    Template "environment.md",
    Template "poc.md",
    Template "report.md",
    Template "recording.md",
    Template "scope.md",
    Template "sweep-rules.md",
    Template "cvss.md",
    Template "scripts/scheduler.js",
    Verbatim "scripts/target-inventory.js",
    Verbatim "scripts/target-map.js",
    Verbatim "scripts/sweep-measure.js",
    Verbatim "scripts/sweep-stretches.js",
    Verbatim "scripts/validate-gaps.js",
    Verbatim "scripts/poc-artifacts.js",
    Verbatim "scripts/report-scenarios.js",
];

/// The prompts of every security session.
pub(crate) fn prompts() -> Prompts {
    static TEMPLATES: LazyLock<Templates> = LazyLock::new(|| {
        let declared = skyhook::product::Product::profile(&crate::product::Security).capabilities;
        let modes: Vec<_> = crate::modes::modes().into_keys().collect();
        let templates = Templates::with(SOURCES, &declared, &modes);
        templates.expect("embedded templates parse")
    });
    let persona = "security/persona.md"
        .parse()
        .expect("template name is nonblank");
    Prompts::host(&TEMPLATES, persona)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};
    use skyhook::config::mode::Instructions;
    use skyhook_display::{
        config::mode::Mode,
        identity::AgentId,
        tool::policy::{Capability, CapabilitySet},
    };

    use super::*;
    use crate::{
        capabilities::SecurityCapability,
        store::{
            ComponentId, NodeId, PathId, Store, Verdict,
            tests::{HIGH, NONE, component, flaw, path, scenario, sweep},
        },
        tools::tests::{Fixture, bounded, capabilities},
    };

    /// Script `name` as the root is shown it, without its first line, which declares its
    /// inputs.
    fn script(name: &str) -> String {
        let root = crate::modes::root();
        let modes = crate::modes::modes();
        let mode = Mode {
            instructions: Some(Instructions::Template(
                format!("security/scripts/{name}").parse().unwrap(),
            )),
            ..modes[&root].clone()
        };
        let agent = skyhook::prompts::Agent {
            depth: 0,
            available_depth: 1,
            capabilities: mode.capabilities.set(),
            mode: Some(&root),
            modes: &modes,
            workspace: &"/workspace".into(),
            target: &skyhook_config::target::TargetRef::Root,
            definition: None,
            facts: None,
            rooting: skyhook_display::product::Rooting::Workspace,
        };
        let edition = prompts().edition(&mode, &agent).unwrap();
        let text = edition.instructions.unwrap();
        text.as_str().split_once('\n').unwrap().1.to_owned()
    }

    impl Fixture {
        /// A run whose children are [`Children`] deciding by brief with `then`, with every mode
        /// and the capabilities they need.
        async fn with_children(then: impl Fn(&str) -> Then + Send + Sync + 'static) -> Self {
            Self::asking(then, crate::store::tests::gone()).await
        }

        /// [`Fixture::with_children`] whose root's questions go to `questions`.
        async fn asking(
            then: impl Fn(&str) -> Then + Send + Sync + 'static,
            questions: Arc<dyn skyhook::agent::QuestionHandler>,
        ) -> Self {
            let children = Arc::new(Children(Arc::new(then)));
            let capabilities = capabilities(
                [
                    Capability::Write,
                    Capability::Exec,
                    Capability::Network,
                    Capability::Agents,
                    Capability::Mcp,
                    Capability::Targets,
                    Capability::Interactive,
                ]
                .into_iter()
                .chain(SecurityCapability::ALL.map(SecurityCapability::capability)),
            );
            let harness = move |root: &std::path::Path| {
                let mut config = crate::store::tests::harness_on(root, children);
                config.modes.modes = crate::modes::modes();
                config.prompts = crate::prompts::prompts();
                config.questions = Some(questions);
                config
            };
            Self::built(capabilities, crate::tools::registry().unwrap(), harness).await
        }

        /// Prepare the graph without launching script jobs for the setup calls.
        async fn seed<T: Send + 'static>(
            &self,
            setup: impl FnOnce(&Store, &AgentId) -> T + Send + 'static,
        ) -> T {
            let store = Store::of(self.session.store().extension().unwrap());
            let agent = self.session.root_agent().clone();
            tokio::task::spawn_blocking(move || setup(&store, &agent))
                .await
                .unwrap()
        }
    }

    fn all_capabilities() -> CapabilitySet {
        capabilities(
            [Capability::Write]
                .into_iter()
                .chain(SecurityCapability::ALL.map(SecurityCapability::capability)),
        )
    }

    /// Before and after the first report, the script reads both the validated scenario with its
    /// settling test and its unproven sibling still waiting on a deployment answer.
    #[tokio::test]
    async fn the_report_script_reads_the_group_and_its_previous_report() {
        let fixture = Fixture::with_children(|brief| {
            if brief.ends_with("unproven") {
                Then::Record(|id| review_calls(id, Verdict::Unproven))
            } else {
                Then::Record(|id| review_calls(id, Verdict::Validated))
            }
        })
        .await;
        let group = r#"
            const research = async (action, args) => (await tool['research_' + action](args)).unwrap();
            const at = (file, line) => ({code: {file, start_line: line, end_line: line}});
            const [component] = await research('upsert', {records:[{kind:'component',title:'parser',body:'request parser',in_scope:true,files:['input.c']}]});
            const [input] = await research('upsert', {records:[{kind:'state',scope:'input',title:'request',body:'raw request bytes',location:at('input.c',1),trust:'untrusted'}]});
            const [path] = await research('upsert', {records:[{kind:'path',title:'request parsing',body:'raw request parsing',steps:[{component,note:'parse is called on every request'}]}]});
            await research('link', {add:[{path_state:{path,state:input,access:'read',location:at('input.c',1)}}]});
            const [flaw] = await research('upsert', {records:[{kind:'flaw',title:'Unchecked copy',body:'the request length is copied into a fixed buffer',component,location:at('input.c',8),cwe:120}]});
            const [candidate] = await research('upsert', {records:[{kind:'candidate',title:'Unchecked copy',body:'request length overflows a fixed buffer',paths:[path],flaws:[flaw]}]});
            await research('assess', {candidate,vector:'CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N',note:'unauthenticated request controls memory corruption'});
            const [deployment] = await research('upsert', {records:[{kind:'premise',scope:'deployment',title:'profile',body:'the profile is enabled'}]});
            const [other] = await research('upsert', {records:[{kind:'path',title:'profile',body:'optional profile',steps:[{component,note:'parse'}]}]});
            await research('link', {add:[{path_premise:{path:other,premise:deployment}}]});
            const [sibling] = await research('upsert', {records:[{kind:'candidate',title:'optional',body:'optional input',paths:[other],flaws:[flaw]}]});
            const review = (id, verdict) => tool.agent({mode:'validate',depth:1,name:`validate-${id}`,prompt:`Review candidate ${id}. ${verdict}`});
            await review(sibling, 'unproven');
            await review(candidate, 'validated');
            await research('test', {candidate,result:'unavailable',note:'missing environment'});
            const settling = await research('test', {candidate,result:'failed',note:'no crash'});
            return {flaw, candidate, sibling, settling, deployment};
        "#;
        let ids = fixture.script(group).await;
        let synthesis = fixture.success("research_synthesis", json!({})).await;
        assert_eq!(synthesis["asked"][0]["premise"], ids["deployment"]);
        let body = script("report-scenarios.js");
        let script = format!("const root = {};\n{body}", ids["flaw"]);
        let first = fixture.script(script.clone()).await;
        let scenarios = &first["scenarios"];
        assert_eq!(scenarios[0]["id"], ids["candidate"]);
        assert_eq!(scenarios[0]["status"], "validated");
        assert_eq!(scenarios[1]["id"], ids["sibling"]);
        assert_eq!(scenarios[1]["status"], "unproven");
        assert_eq!(
            scenarios[0]["tests"][1]["id"], ids["settling"],
            "every test of the scenario: {first}"
        );
        assert_eq!(first["previous"], Value::Null, "{first}");
        let report = json!({"root":ids["flaw"],"title":"Unchecked copy",
            "summary":"Any request overflows.","affected":"Every version.","cause":"No bound.",
            "reproduction":"Send 65 bytes.","fix":"Check it.","not_shown":"None."});
        let finding = fixture.success("research_report", report).await;
        let again = fixture.script(script).await;
        assert_eq!(again["scenarios"], first["scenarios"]);
        assert_eq!(
            (&again["previous"]["id"], &again["previous"]["current"]),
            (&finding, &json!(true)),
            "{again}"
        );
        assert_eq!(again["previous"]["cause"], "No bound.", "{again}");
        fixture.close().await;
    }

    /// The validation script lists what the candidate's verdict still rests on: here an
    /// undecided premise of its flaw, a flaw off every action's steps until an action reaches
    /// its component, and the premises of a path performed twice once.
    #[tokio::test]
    async fn the_validation_script_lists_an_undecided_premise_and_a_flaw_off_its_actions() {
        let fixture = Fixture::new(all_capabilities()).await;
        let (first, later, other) = fixture
            .seed(|store, agent| {
                let first = scenario(store, agent, "parser");
                let (later, second) = sweep_path(store, agent, "store");
                (first, later, flaw(store, agent, second))
            })
            .await;
        let candidate = first.candidate;
        let premise = fixture
            .success("research_upsert", json!({"records":[{"kind":"premise","title":"the listener is enabled","body":"set at startup","scope":"code"}]}))
            .await[0]
            .clone();
        let link = json!({"add":[{"flaw_premise":{"flaw":first.flaw,"premise":premise}}]});
        fixture.success("research_link", link).await;
        let body = script("validate-gaps.js");
        let gaps = async || {
            let result = fixture
                .script(format!("const candidates = [{candidate}];\n{body}"))
                .await;
            result[0]["gaps"].clone()
        };
        let undecided = format!(
            "code premise {premise} of flaw {} is undecided: the listener is enabled",
            first.flaw
        );
        assert_eq!(gaps().await, json!([undecided]));
        let chain =
            json!({"records":[{"kind":"candidate","id":candidate,"flaws":[first.flaw, other]}]});
        fixture.success("research_upsert", chain).await;
        let off = format!("flaw {other} lies off every action's steps: a missing step or action?");
        assert_eq!(gaps().await, json!([undecided, off]));
        let actions =
            json!({"records":[{"kind":"candidate","id":candidate,"paths":[first.path, later]}]});
        fixture.success("research_upsert", actions).await;
        assert_eq!(gaps().await, json!([undecided]));
        let link = json!({"add":[{"path_premise":{"path":later,"premise":premise}}]});
        fixture.success("research_link", link).await;
        let repeated = json!({"records":[{"kind":"candidate","id":candidate,"paths":[later, first.path, later]}]});
        fixture.success("research_upsert", repeated).await;
        let on_path =
            format!("code premise {premise} of path {later} is undecided: the listener is enabled");
        assert_eq!(gaps().await, json!([undecided, on_path]), "once per path");
        fixture.close().await;
    }

    /// The target's mapping script records a component per entry of the map, in the scope as the
    /// entry says, with the files its patterns match that no earlier entry took and the
    /// interfaces it names, one naming only interfaces among them.
    #[tokio::test]
    async fn the_mapping_script_assigns_each_file_once() {
        let fixture = Fixture::new(all_capabilities()).await;
        for file in ["src/net/a.c", "src/net/b.c", "src/parse.c"] {
            let path = fixture.root.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "int x;\n").unwrap();
        }
        let body = script("target-map.js");
        let map = r#"[{title: "net", body: "network input", in_scope: false, patterns: ["src/net/**"]}, {title: "core", body: "the rest", in_scope: true, patterns: ["src/**"], interfaces: ["core-api"]}, {title: "gateway", body: "fronts it", in_scope: true, interfaces: ["gateway-http"]}, {title: "absent", body: "matches nothing", in_scope: false, patterns: ["lib/**"]}]"#;
        let result = fixture.script(format!("const map = {map};\n{body}")).await;
        let mut files = Vec::new();
        for id in result["components"].as_array().unwrap() {
            let nodes = fixture.success("research_node", json!({"ids":[id]})).await;
            files.push(["in_scope", "files", "interfaces"].map(|field| nodes[0][field].clone()));
        }
        assert_eq!(
            files,
            [
                [
                    json!(false),
                    json!(["src/net/a.c", "src/net/b.c"]),
                    json!([])
                ],
                [json!(true), json!(["src/parse.c"]), json!(["core-api"])],
                [json!(true), json!([]), json!(["gateway-http"])],
            ],
            "{result}"
        );
        fixture.close().await;
    }

    /// The sweep's measuring script sizes each file of the components its path's steps enter
    /// from the directory listings, leaving out a listed file no step's component holds.
    #[tokio::test]
    async fn the_sweep_script_measures_its_files() {
        let fixture = Fixture::new(capabilities([SecurityCapability::Research.capability()])).await;
        for (file, bytes) in [
            ("src/a.c", 10),
            ("src/b.c", 3),
            ("src/other.c", 5),
            ("main.c", 1),
        ] {
            let path = fixture.root.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x".repeat(bytes)).unwrap();
        }
        let path = fixture.script(r#"
            const research = async (action, args) => (await tool['research_' + action](args)).unwrap();
            const [parser, main] = await research('upsert', {records:[
                {kind:'component',title:'parser',body:'parses',in_scope:true,files:['src/a.c','src/b.c']},
                {kind:'component',title:'main',body:'starts',in_scope:true,files:['main.c']}]});
            const [path] = await research('upsert', {records:[{kind:'path',title:'request',body:'request',steps:[{component:main,note:'reads'},{component:parser,note:'parses'}]}]});
            return path;
        "#).await;
        let body = script("sweep-measure.js");
        let source = json!(fixture.root.path());
        let result = fixture
            .script(format!("const path = {path}, source = {source};\n{body}"))
            .await;
        assert_eq!(
            result,
            json!({"steps": 2, "files": 3, "bytes": 14, "largest": [
                {"file": "src/a.c", "bytes": 10}, {"file": "src/b.c", "bytes": 3}, {"file": "main.c", "bytes": 1},
            ]})
        );
        fixture.close().await;
    }

    /// Runs `body` after `stubs`, which declare the `tool` and `receive` it uses and its
    /// inputs, and returns `returned`, which reads the body's result as `outcome`.
    async fn run_template(fixture: &Fixture, stubs: &str, body: &str, returned: &str) -> Value {
        fixture
            .script(format!(
                "{stubs}\nconst outcome = await (async () => {{ {body} }})();\nreturn {returned};"
            ))
            .await
    }

    /// What a scripted child does once it has begun the work its brief names.
    #[derive(Clone, Copy, Debug)]
    enum Then {
        Fail,
        /// Fails before it begins.
        Unbegun,
        /// Makes the research calls, each a tool and its arguments, of the first subject it
        /// began, one a response, then replies.
        Record(fn(&Value) -> Vec<(&'static str, Value)>),
        /// Runs until it is cancelled.
        Hang,
    }

    /// Marks the path it began swept.
    const SWEEP: Then = Then::Record(|path| {
        vec![(
            "research_set_status",
            json!({"record": {"kind": "path", "id": path, "status": "swept"}, "note": "walked it"}),
        )]
    });

    /// Score the candidate a review began, then record its verdict.
    fn review_calls(candidate: &Value, verdict: Verdict) -> Vec<(&'static str, Value)> {
        vec![
            (
                "research_assess",
                json!({"candidate": candidate, "vector": HIGH, "note": "unauthenticated request controls memory corruption"}),
            ),
            (
                "research_verdict",
                json!({"candidate": candidate, "verdict": verdict, "note": "reviewed the path"}),
            ),
        ]
    }

    type Decide = Arc<dyn Fn(&str) -> Then + Send + Sync>;

    /// A provider standing in for every child the scheduler launches: a child's first
    /// response begins the work its brief names, as a child's first call does, and its next
    /// does what the decision makes of its brief.
    struct Children(Decide);

    struct Child {
        then: Decide,
        responses: usize,
    }

    impl skyhook::provider::Provider for Children {
        fn open_context(
            &self,
            _: skyhook_display::provider::protocol::ContextId,
        ) -> Result<
            Box<dyn skyhook::provider::ProviderContext>,
            skyhook_display::provider::ProviderError,
        > {
            Ok(Box::new(Child {
                then: self.0.clone(),
                responses: 0,
            }))
        }
    }

    impl skyhook::provider::ProviderContext for Child {
        fn invoke(
            &mut self,
            request: skyhook_display::provider::protocol::ModelRequest,
        ) -> skyhook::provider::ResponseStream {
            use futures_util::StreamExt;
            use skyhook_display::provider::{
                ProviderErrorKind,
                protocol::{
                    AssistantItem, BlockId, Completion, Entry, ItemId, Message, ResponseEvent,
                    TextBlock, ToolCall, UserContent,
                },
            };
            let id = |id: &str| ItemId::try_from(id.to_owned()).unwrap();
            let call = |name: &str, arguments: Value| {
                let call = ToolCall::new(name, name, arguments).unwrap();
                let item = AssistantItem::ToolCall {
                    id: id(name),
                    position: 0.into(),
                    call,
                };
                Ok(Completion::tool_use(vec![item]).unwrap())
            };
            let answer = || {
                let text = TextBlock {
                    id: BlockId::try_from("reply:0".to_owned()).unwrap(),
                    position: 0.into(),
                    text: "done".to_owned(),
                };
                let item = AssistantItem::Text {
                    id: id("reply"),
                    position: 0.into(),
                    blocks: vec![text],
                };
                Ok(Completion::answer(vec![item]).unwrap())
            };
            let brief = (request.context.iter()).find_map(|entry| match entry {
                Entry::Message(Message::User(content)) => {
                    content.iter().find_map(|content| match content {
                        UserContent::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            });
            // Only the root runs without a brief: told its background question ended, it is done.
            let Some(brief) = brief else {
                return futures_util::stream::iter([answer().map(ResponseEvent::End)]).boxed();
            };
            let work = begin(&brief);
            let failed = || Err(ProviderErrorKind::Authentication.error("the child failed"));
            self.responses += 1;
            let completion = match (self.responses, (self.then)(&brief)) {
                (1, Then::Unbegun) => failed(),
                (1, _) => call("research_begin", work),
                (2, Then::Fail) => failed(),
                (2, Then::Hang) => return futures_util::stream::pending().boxed(),
                (made, Then::Record(calls)) => match calls(&work["subjects"][0]).get(made - 2) {
                    Some((tool, arguments)) => call(tool, arguments.clone()),
                    None => answer(),
                },
                _ => answer(),
            };
            futures_util::stream::iter([completion.map(ResponseEvent::End)]).boxed()
        }
    }

    /// The `research_begin` arguments a brief's first work asks for, from the phase and the node
    /// ids the scheduler names in it: "Settle premises 4, 5.".
    fn begin(brief: &str) -> Value {
        let work = brief.split(['.']).next().unwrap();
        let (head, ids) = work.split_at(work.find(|c: char| c.is_ascii_digit()).unwrap());
        let phase = match head.trim().trim_end_matches('s') {
            "Sweep path" => "sweep",
            "Check state" => "check",
            "Settle premise" => "settle",
            "Chain flaw" => "chain",
            "Review candidate" => "review",
            "Test candidate" => "test",
            "Report root flaw" => "report",
            other => panic!("no phase is briefed as {other:?}"),
        };
        let subjects: Vec<u64> = ids.split(", ").map(|id| id.parse().unwrap()).collect();
        json!({"phase": phase, "subjects": subjects})
    }

    /// Stubs recording each launch's brief before the real child runs, and a `receive` no
    /// steering reaches.
    const RECORDING: &str = "const started = [], real = globalThis.tool;
        const tool = {
            jobs: real.jobs, research_startable: real.research_startable,
            research_synthesis: real.research_synthesis,
            agent: args => (started.push(args.prompt), real.agent(args)),
        };
        const receive = () => new Promise(() => {});";

    /// A path through its own component, owing a sweep.
    fn sweep_path(store: &Store, agent: &AgentId, name: &str) -> (PathId, ComponentId) {
        let component = component(store, agent, name);
        (path(store, agent, name, &[component]), component)
    }

    /// The scheduler's launch briefs, each cut to its first sentence: its work and subjects.
    const HEADS: &str = "started.map(p => p.split('. ')[0])";

    /// The scheduler launches what the store starts, briefing each child with its work's phase
    /// and node ids. A launch still waiting to begin holds its node: it is not launched again. With one worker
    /// and a long queue, the rows it reads grow with the work, not with its square. Every child
    /// fails, so each node is tried twice, a child that never began counting as a try, then
    /// exhausted with its last reply, which releases the chain a sweep held back.
    #[tokio::test]
    async fn the_scheduler_launches_and_briefs_what_can_start() {
        let unbegun = Arc::new(std::sync::OnceLock::<String>::new());
        let briefed = unbegun.clone();
        let fixture = Fixture::with_children(move |brief| {
            match briefed.get().is_some_and(|path| brief.starts_with(path)) {
                true => Then::Unbegun,
                false => Then::Fail,
            }
        })
        .await;
        let scheduler = script("scheduler.js");
        let wide = fixture
            .seed(|store, agent| ["a", "b"].map(|name| sweep_path(store, agent, name).0))
            .await;
        // The first launch begins once the other sweep is exhausted.
        let stubs = "let launched = 0, waiting = null, begin;
            const held = [], real = globalThis.tool;
            const others = new Promise(resolve => begin = resolve);
            const tool = {
                jobs: real.jobs, research_synthesis: real.research_synthesis,
                research_startable: async args => {
                    if (waiting !== null) held.push(args.running.includes(waiting));
                    return real.research_startable(args);
                },
                agent: async args => {
                    if (++launched === 3) begin();
                    if (launched > 1) return real.agent(args);
                    waiting = Number(args.prompt.match(/\\d+/)[0]);
                    await others;
                    waiting = null;
                    return real.agent(args);
                },
            };
            const receive = () => new Promise(() => {});
            const workers = 4, artifacts = 'artifacts', source = '.';";
        let returned = "{launched, held, exhausted: outcome.synthesis.exhausted.length}";
        let result = run_template(&fixture, stubs, &scheduler, returned).await;
        assert_eq!(result["launched"], json!(4), "{result}");
        assert_eq!(result["exhausted"], json!(2), "{result}");
        let held = result["held"].as_array().unwrap();
        assert!(
            !held.is_empty() && held.iter().all(|running| running == true),
            "{result}"
        );

        let (paths, flaw) = fixture
            .seed(|store, agent| {
                let paths = ["c", "d", "e"].map(|name| sweep_path(store, agent, name));
                let flaw = flaw(store, agent, paths[0].1);
                (paths.map(|(path, _)| path), flaw)
            })
            .await;
        let first = paths[0];
        unbegun.set(format!("Sweep path {first}.")).unwrap();
        let stubs = format!(
            "let rows = 0;
            {RECORDING}
            tool.research_startable = async args => {{ const result = await real.research_startable(args); rows += result.unwrap().items.length; return result; }};
            const workers = 1, artifacts = 'artifacts', source = '.';"
        );
        let returned = format!(
            "{{rows, started: {HEADS}, exhausted: outcome.synthesis.exhausted.map(e => [e.phase, e.node]), reply: outcome.synthesis.exhausted.find(e => e.node === {first}).reply}}"
        );
        let mut result = run_template(&fixture, &stubs, &scheduler, &returned).await;
        let rows = result["rows"].take().as_u64().unwrap();
        let reply = result["reply"].take();
        let launches = paths
            .iter()
            .map(|path| format!("Sweep path {path}"))
            .chain([format!("Chain flaw {flaw}")])
            .flat_map(|head| [head.clone(), head]);
        assert_eq!(
            result["started"],
            json!(launches.collect::<Vec<_>>()),
            "{result}"
        );
        assert!(rows <= 8, "{rows} rows for 8 launches");
        let exhausted = (wide.iter().chain(&paths))
            .map(|path| json!(["sweep", path]))
            .chain([json!(["chain", flaw])]);
        assert_eq!(
            result["exhausted"],
            json!(exhausted.collect::<Vec<_>>()),
            "{result}"
        );
        let reply = reply.as_str().unwrap();
        let class = "the child's model request failed: Authentication";
        assert!(reply.ends_with(class), "{reply}");
        fixture.close().await;
    }

    /// A task's read returns its finished child's reply after its job ended, by the id the
    /// synthesis names for the subject its tasks left exhausted.
    #[tokio::test]
    async fn a_finished_tasks_reply_is_read_by_the_id_its_exhaustion_names() {
        let fixture = Fixture::with_children(|_| {
            Then::Record(|path| {
                vec![(
                    "research_evidence",
                    json!({"node": path, "items": [{"stance": "context", "note": "looked"}]}),
                )]
            })
        })
        .await;
        let (path, _) = fixture
            .seed(|store, agent| sweep_path(store, agent, "decoder"))
            .await;
        let result = fixture.script(format!(r#"
            for (let i = 0; i < 2; i++) await tool.agent({{mode: "sweep", depth: 1, name: `sweep-${{i}}`, prompt: "Sweep path {path}."}});
            const [exhausted] = (await tool.research_synthesis()).unwrap().exhausted;
            const task = (await tool.research_task({{id: exhausted.tasks.at(-1)}})).unwrap();
            return {{tasks: exhausted.tasks.length, subjects: task.subjects, state: task.state, reply: task.reply}};
        "#)).await;
        assert_eq!(
            result,
            json!({"tasks": 2, "subjects": [path], "state": "completed", "reply": "done"})
        );
        fixture.close().await;
    }

    /// Whoever attends, who answers nothing.
    struct Unanswered;
    impl skyhook::agent::QuestionHandler for Unanswered {
        fn ask(
            &self,
            _: skyhook_display::identity::AgentId,
            _: Vec<skyhook_display::agent::Question>,
            _: bool,
        ) -> skyhook::agent::QuestionFuture {
            Box::pin(std::future::pending())
        }
    }

    /// While the root's question to the user is open, the scheduler starts other work but no
    /// review; once the question closes, the same run starts it.
    #[tokio::test]
    async fn the_scheduler_holds_reviews_while_the_root_asks() {
        // A score below threshold completes the review without follow-up work.
        let respond = |brief: &str| match brief.split(' ').next() {
            Some("Sweep") => SWEEP,
            Some("Review") => Then::Record(|candidate| {
                vec![(
                    "research_assess",
                    json!({"candidate": candidate, "vector": NONE, "note": "no impact"}),
                )]
            }),
            _ => Then::Fail,
        };
        let fixture = Fixture::asking(respond, Arc::new(Unanswered)).await;
        let (other, candidate) = fixture
            .seed(|store, agent| {
                let (other, _) = sweep_path(store, agent, "other");
                let service = scenario(store, agent, "service");
                sweep(store, service.path);
                (other, service.candidate)
            })
            .await;
        // The question closes in the scheduler's wait for it once the sweep is done, when only
        // that wait keeps the run going.
        let stubs = "let open = true, swept;
            const done = new Promise(resolve => swept = resolve), started = [], real = globalThis.tool;
            const question = (await real.ask({header: 'profile', prompt: 'Which deployment?', bg: true})).id;
            const sleep = async () => { await done; if (open) { open = false; await real.control({job: question, cancel: true}); } };
            const tool = {
                jobs: real.jobs, research_startable: real.research_startable,
                research_synthesis: real.research_synthesis,
                agent: async args => {
                    started.push([args.prompt.split('. ')[0], open]);
                    const result = await real.agent(args);
                    swept();
                    return result;
                },
            };
            const receive = () => new Promise(() => {});
            const workers = 2, artifacts = 'artifacts', source = '.';";
        let result = run_template(&fixture, stubs, &script("scheduler.js"), "started").await;
        assert_eq!(
            result,
            json!([
                [format!("Sweep path {other}"), true],
                [format!("Review candidate {candidate}"), false],
            ])
        );
        fixture.close().await;
    }

    /// The scheduler keeps nothing the store does not: killed while one child runs and a
    /// relaunch waits to begin, a new scheduler gives the node whose child failed once
    /// exactly one more try, and the killed child's node its second, then each is exhausted.
    #[tokio::test]
    async fn a_rerun_scheduler_carries_over_what_the_killed_one_tried() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        // The parser's children run until the first scheduler is killed; every other fails.
        let killing = Arc::new(AtomicBool::new(true));
        let hangs = killing.clone();
        let parsing = Arc::new(std::sync::OnceLock::<String>::new());
        let briefed = parsing.clone();
        let fixture = Fixture::with_children(move |brief| {
            let parser = briefed
                .get()
                .is_some_and(|parser| brief.starts_with(parser));
            match parser && hangs.load(SeqCst) {
                true => Then::Hang,
                false => Then::Fail,
            }
        })
        .await;
        let [decoder, parser] = fixture
            .seed(|store, agent| ["decoder", "parser"].map(|name| sweep_path(store, agent, name).0))
            .await;
        parsing.set(format!("Sweep path {parser}.")).unwrap();
        // The decoder's second launch never reaches its child.
        let killed = format!(
            "{RECORDING}
            tool.agent = args => (started.push(args.prompt), started.filter(p => p === args.prompt).length > 1 && args.prompt.startsWith('Sweep path {decoder}.') ? new Promise(() => {{}}) : real.agent(args));
            const workers = 2, artifacts = 'artifacts', source = '.';"
        );
        let store = Store::of(fixture.session.store().extension().unwrap());
        let mut updates = fixture.session.store().observe().updates;
        let tried = async {
            loop {
                let store = store.clone();
                let tasks = tokio::task::spawn_blocking(move || {
                    store
                        .task_page(crate::store::Page::default())
                        .unwrap()
                        .items
                })
                .await
                .unwrap();
                let state = |path: PathId| {
                    (tasks.iter())
                        .filter(|task| task.subjects == [NodeId::from(path)])
                        .map(|task| task.state)
                        .collect::<Vec<_>>()
                };
                use skyhook_display::job::JobState::{Failed, Running};
                if state(decoder) == [Failed] && state(parser) == [Running] {
                    break;
                }
                // A begun task's call and a job's move each journal a record; a lag skipped some.
                if let Err(tokio::sync::broadcast::error::RecvError::Closed) = updates.recv().await
                {
                    panic!("the session closed");
                }
            }
            let script = (fixture.session.jobs().active(fixture.session.root_agent()))
                .into_iter()
                .find(|job| job.spec.tool == "script")
                .unwrap();
            fixture.session.cancel_job(script.id).await.unwrap();
            killing.store(false, SeqCst);
        };
        // Killed, the script fails; what it left is the store's.
        let scheduler = script("scheduler.js");
        let run = fixture.session.run_script(format!("{killed}\n{scheduler}"));
        let _ = bounded(async { tokio::join!(run, tried) }).await;

        let stubs =
            format!("{RECORDING}\nconst workers = 2, artifacts = 'artifacts', source = '.';");
        let returned = format!(
            "{{started: {HEADS}, exhausted: outcome.synthesis.exhausted.map(e => [e.phase, e.node])}}"
        );
        let result = run_template(&fixture, &stubs, &scheduler, &returned).await;
        assert_eq!(
            result,
            json!({
                "started": [
                    format!("Sweep path {decoder}"),
                    format!("Sweep path {parser}"),
                ],
                "exhausted": [["sweep", decoder], ["sweep", parser]],
            })
        );
        fixture.close().await;
    }
}
