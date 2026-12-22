//! One script on the session's connected root. Requests run with the authority
//! of this invocation; the root supplies neither caller nor job identities.

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use skyhook_display::job::JOB_VIEW_SCHEMAS;
use skyhook_root::script::{Event, Incoming, Record, Scope, Script, reply};
use skyhook_script::{Finished, JsError, Returned};
use skyhook_tools::{output::SettledView, spec::ReadTool};
use skyhook_worker::{
    fs::spill::SpillName,
    op::{CHUNK_BYTES, Input},
};
use tokio::{sync::mpsc, task::JoinSet};

use super::{ScriptConsole, ToolContext, ToolError};

static SETTLED: LazyLock<Arc<SettledView>> =
    LazyLock::new(|| Arc::new(SettledView::new(&JOB_VIEW_SCHEMAS.view)));

pub(super) async fn run(
    tools: Vec<ReadTool>,
    context: &ToolContext,
    root: &crate::remote::ConnectedRoot,
    source: String,
    config: String,
    request: impl Fn(String) -> BoxFuture<'static, String>,
    console: ScriptConsole,
) -> Result<Returned, ToolError> {
    let session = context.store().id().to_string();
    let location = context.caller_location();
    let scope = (!tools.is_empty()).then(|| Scope {
        session: session.clone(),
        parent: context.job(),
        workspace: location.workspace.clone(),
        tools: tools.clone(),
        view: SETTLED.clone(),
    });
    let (mut writer, input) = tokio_util::io::simplex::new(CHUNK_BYTES);
    let script = Script {
        source,
        config,
        scope,
        input: Input::new(input),
    };
    let mut calls = JoinSet::new();
    let result = async {
        let start = root.script(script, &session, context.cancellation_token());
        let mut running = tokio::select! {
            biased;
            () = context.cancelled() => return Ok(Err(JsError::Cancelled)),
            started = start => Incoming::new(started?),
        };
        // Keep input independent of event credit. Cancellation drops the sole
        // writer even mid-reply, without waiting for callbacks or stopping the
        // event drain. The job's cancellation watchdog still bounds the drain.
        let (send, mut replies) = mpsc::channel::<(u64, String)>(1);
        let stop = context.cancellation_token();
        calls.spawn(async move {
            let write = async {
                while let Some((id, response)) = replies.recv().await {
                    if reply(&mut writer, id, &response).await.is_err() {
                        break;
                    }
                }
            };
            stop.run_until_cancelled(write).await;
        });
        loop {
            let event = tokio::select! {
                Some(done) = calls.join_next() => {
                    done.map_err(|error| ToolError::failed(error.to_string()))?;
                    continue;
                }
                event = running.event() => event.map_err(ToolError::failed)?,
            };
            match event {
                Some(Event::Requests(_)) if context.is_cancelled() => continue,
                Some(Event::Requests(batch)) => {
                    // Issue the whole batch before any callback (notably wait) runs.
                    let issued: Vec<_> = batch
                        .into_iter()
                        .map(|(id, body)| (id, request(body)))
                        .collect();
                    for (id, response) in issued {
                        let send = send.clone();
                        calls.spawn(async move {
                            let _ = send.send((id, response.await)).await;
                        });
                    }
                }
                Some(Event::Console { text, stderr }) => {
                    let console = console.clone();
                    skyhook_base::blocking(move || {
                        console.write(stderr, |writer| writer.write_text(&text))
                    })
                    .await?;
                }
                Some(Event::Reading(reading)) => {
                    let script = context.job();
                    context
                        .store()
                        .enqueue(move |state| state.jobs.reading(script, reading));
                }
                Some(Event::Records(records)) => {
                    if !records
                        .iter()
                        .all(|record| delegated(record, &tools, &session))
                    {
                        return Err(ToolError::failed("script reported an undelegated read"));
                    }
                    context
                        .jobs()
                        .record_script_calls(
                            context.agent().clone(),
                            context.job(),
                            location.clone(),
                            records,
                        )
                        .await?;
                }
                None => break,
            }
        }
        let end = running.end().await?.map_err(ToolError::failed)?;
        Ok(end.and_then(Finished::decode))
    }
    .await;
    super::finish_script(context, calls, result).await
}

fn delegated(record: &Record, tools: &[ReadTool], session: &str) -> bool {
    tools.contains(&record.receipt.tool())
        && record.receipt.file().is_none_or(|file| {
            SpillName::of(file.path.as_str()).is_some_and(|name| {
                let (owner, _) = name.into();
                owner == session
            })
        })
}

#[cfg(test)]
mod tests {
    use std::{assert_matches, fs, sync::OnceLock};

    use serde_json::json;
    use skyhook_display::{codec::encode, job::JobState, session::Page};
    use skyhook_tools::{builtins::Read, spec::TargetTool};
    use skyhook_worker::local::Local;

    use super::super::ToolExecutor;
    use super::*;
    use crate::{
        remote::tests::ServingConnector,
        target::TargetRouter,
        tests::{RecordingPolicy, TestRuntime, bounded, script, script_executor},
        tool::{
            ToolRegistryBuilder,
            catalog::ToolOptions,
            policy::{AllowAll, Policy},
            target_tools,
        },
    };

    fn reads() -> ToolRegistryBuilder {
        let mut builder = ToolRegistryBuilder::default();
        target_tools::filesystem(&mut builder).unwrap();
        target_tools::search(&mut builder).unwrap();
        builder
    }

    fn connected(
        runtime: &TestRuntime,
        builder: ToolRegistryBuilder,
        policy: Arc<dyn Policy>,
    ) -> (
        ToolExecutor,
        Arc<OnceLock<ToolExecutor>>,
        Arc<ServingConnector>,
    ) {
        let root = runtime.root.path();
        let connector = ServingConnector::spilling(root, &root.join("daemon-spills"));
        let router = TargetRouter::connected(&runtime.jobs, connector.clone(), policy);
        let facts = Local::new(root.to_owned()).facts();
        let (executor, slot) = script_executor(runtime.jobs.clone(), builder, router, facts);
        (executor, slot, connector)
    }

    #[tokio::test]
    async fn delegated_reads_project_the_same_script_views_as_callbacks() {
        let runtime = TestRuntime::new().await;
        let dir = runtime.root.path().join("dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file"), "needle").unwrap();
        let source = r#"
            const file = await tool.read({path:'dir/file'});
            const listing = await tool.read({path:'dir'});
            const paths = await tool.glob({path:'dir',pattern:'*'});
            const hits = await tool.search({path:'dir',pattern:'needle'});
            return {
                views: [file, listing, paths, hits].map(view =>
                    [JSON.stringify(view), view.state, view.unwrap()]),
                lists: [listing.result.entries.symlinks, hits.result.skipped]
            };
        "#;
        let evaluate = async |policy: Arc<dyn Policy>| {
            let (executor, _slot, connector) = connected(&runtime, reads(), policy);
            let run = bounded(script(&executor, &runtime.agent, source.into(), false)).await;
            assert!(!run.is_error, "{}", run.output.value);
            let children = runtime
                .jobs
                .children(run.job, Page::First, 10)
                .await
                .unwrap();
            assert_eq!(children.len(), 4);
            for child in &children {
                let schema = child.spec.output_schema.as_ref().unwrap();
                assert!(schema.get("$schema").is_none());
                let mut without = (*child.spec).clone();
                without.output_schema = None;
                assert!(encode(&child.spec).unwrap().len() <= encode(&without).unwrap().len() + 2);
            }
            (run.output, connector.served(), children)
        };
        let (local, served, delegated) = evaluate(Arc::new(AllowAll)).await;
        assert_eq!(served, ["Script"]);
        let (checked, served, callbacks) = evaluate(RecordingPolicy::allowing()).await;
        assert_ne!(served, ["Script"]);
        for (local, callback) in delegated.iter().zip(callbacks) {
            assert_eq!(local.spec.output_schema, callback.spec.output_schema);
        }
        assert_eq!(local.value, checked.value);
        assert!(local.presented.fields().eq(checked.presented.fields()));
    }

    #[test]
    fn connected_stderr_progresses_with_one_blocking_thread() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(async {
            let runtime = TestRuntime::new().await;
            let (executor, _slot, _) =
                connected(&runtime, ToolRegistryBuilder::default(), Arc::new(AllowAll));
            let source = "console.error('saved');";
            let run = script(&executor, &runtime.agent, source.into(), false);
            tokio::time::timeout(std::time::Duration::from_secs(20), run).await
        });
        // Dropping the runtime would wait forever for a deadlocked blocking task.
        rt.shutdown_background();
        assert_eq!(result.unwrap().output.value["result"]["stderr"], "saved\n");
    }

    #[tokio::test]
    async fn connected_script_failures_match_local_errors_and_partial_returns() {
        let runtime = TestRuntime::new().await;
        let (local, _local_slot) =
            crate::tests::tool_executor(runtime.jobs.clone(), runtime.root.path());
        let (remote, _remote_slot, _) =
            connected(&runtime, ToolRegistryBuilder::default(), Arc::new(AllowAll));
        for source in [
            "return {kept:'🦀', bad:()=>0};",
            "throw Object.assign(Error('boom'), {code:42});",
            "}); throw Object.assign(Error('before body'), {code:42}); (0, async () => {",
            "const x = ;",
            "Object.prototype.toJSON = () => undefined; return 1;",
            // A toJSON hook can supply more nesting than the value converter visits.
            "Object.prototype.toJSON = () => {
                delete Object.prototype.toJSON;
                return {value: Array(130).fill(0).reduce(x => [x]), presented: {}};
            }; return 1;",
        ] {
            let run = |executor| bounded(script(executor, &runtime.agent, source.into(), false));
            let expected = run(&local).await.output.value;
            let actual = run(&remote).await.output.value;
            assert!(expected["error"].is_string(), "{source}: {expected}");
            assert_eq!(actual["error"], expected["error"], "{source}");
            assert_eq!(actual["result"], expected["result"], "{source}");
        }
    }

    #[tokio::test]
    async fn connected_reads_are_local_and_selectable_before_the_script_ends() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot, connector) = connected(&runtime, reads(), Arc::new(AllowAll));
        let agent = &runtime.agent;
        let contents = format!("{}needle\n", "line\n".repeat(20_000));
        for name in ["a.txt", "b.txt"] {
            fs::write(runtime.root.path().join(name), &contents).unwrap();
        }
        let source = r#"
            const files = (await tool.glob({pattern:'*.txt'})).unwrap().paths;
            const hits = (await tool.search({pattern:'needle', glob:'*.txt'})).unwrap().matches;
            const sizes = await Promise.all(files.map(async path =>
                (await tool.read({path})).unwrap().content.length));
            console.log(Object.keys(hits).length);
            console.error('saved');
            const jobs = (await tool.jobs({all:true})).unwrap().jobs;
            return {sizes, ids: jobs.filter(job => job.meta.tool === 'read').map(job => job.id)};
        "#;
        let run = bounded(script(&executor, agent, source.into(), false)).await;
        let view = run.output.value;
        assert_eq!(view["result"]["console"], "2\n", "{view}");
        assert_eq!(view["result"]["stderr"], "saved\n");
        let value = &view["result"]["value"];
        assert_eq!(value["sizes"], json!([contents.len(), contents.len()]));
        assert_eq!(connector.served(), ["Script"]);
        let children = runtime.jobs.list(agent).await.unwrap();
        let reads = children.iter().filter(|job| job.spec.tool == "read");
        let ids: Vec<_> = reads
            .map(|job| {
                assert_eq!(job.spec.parent, Some(run.job));
                let path = job.spec.arguments["path"].as_str().unwrap();
                fs::write(runtime.root.path().join(path), "changed").unwrap();
                job.id
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(value["ids"], json!(ids));
        let page = json!({"job": ids[0], "field":"/result/content", "start":20001});
        let saved = executor.run_model(agent, "jobs", page).await.unwrap();
        assert_eq!(
            saved.output.value["presentation"]["preview"]["lines"],
            json!(["needle"])
        );
        // A whole saved view crosses the input stream in multiple chunks.
        let source = format!(
            "return (await tool.jobs({{job:{}}})).unwrap().content.length;",
            ids[1]
        );
        let read = bounded(script(&executor, agent, source, false)).await;
        assert_eq!(read.output.value["result"]["value"], contents.len());
    }

    #[tokio::test]
    async fn connected_scan_lists_the_same_reads_as_paginated_script_children() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot, connector) = connected(&runtime, reads(), Arc::new(AllowAll));
        let agent = &runtime.agent;
        let paths: Vec<_> = (0..150).map(|i| format!("{i:03}.txt")).collect();
        let header = "x".repeat(4_000);
        fs::write(runtime.root.path().join(&paths[0]), &paths[0]).unwrap();
        for path in &paths[1..] {
            fs::write(runtime.root.path().join(path), format!("{header}\n{path}")).unwrap();
        }
        let source = r#"
            const files = (await tool.glob({pattern:'*.txt'})).unwrap().paths;
            for (const path of files) {
                const {content} = (await tool.read({path})).unwrap();
                if (!content.endsWith(path)) throw Error(path);
            }
            const {jobs} = (await tool.jobs({all:true, limit:files.length})).unwrap();
            return jobs.filter(job => job.meta.tool === 'read').map(job => job.id);
        "#;
        let run = bounded(script(&executor, agent, source.into(), false)).await;
        assert_eq!(connector.served(), ["Script"]);

        let mut page = Page::First;
        let mut ids = Vec::new();
        loop {
            let children = runtime.jobs.children(run.job, page, 25).await.unwrap();
            let Some(last) = children.last() else { break };
            page = Page::After(last.id);
            for job in children.iter().filter(|job| job.spec.tool == "read") {
                assert_eq!(job.state, JobState::Completed);
                assert_eq!(job.spec.arguments["path"], paths[ids.len()]);
                ids.push(job.id);
            }
        }
        assert_eq!(ids.len(), paths.len());
        assert_eq!(run.output.value["result"]["value"], json!(ids));
        for i in [1, paths.len() - 1] {
            let path = &paths[i];
            fs::remove_file(runtime.root.path().join(path)).unwrap();
            let page = json!({"job": ids[i], "field":"/result/content", "start":2});
            let saved = executor.run_model(agent, "jobs", page).await.unwrap();
            assert_eq!(
                saved.output.value["presentation"]["preview"]["lines"],
                json!([path])
            );
        }
        connector.fail(true);
        connector.cut();
        let saved = executor
            .run_model(agent, "jobs", json!({"job": ids[0]}))
            .await
            .unwrap();
        assert_eq!(
            saved.output.value["result"],
            json!({"kind":"file", "content":paths[0]})
        );
    }

    #[tokio::test]
    async fn a_host_tool_named_read_is_still_a_callback() {
        let runtime = TestRuntime::new().await;
        let mut builder = ToolRegistryBuilder::default();
        target_tools::search(&mut builder).unwrap();
        builder
            .register::<<Read as TargetTool>::Input>(
                "read",
                "custom read",
                ToolOptions::default(),
                crate::tests::serving(|_, _| async { Ok("custom") }),
            )
            .unwrap();
        fs::write(runtime.root.path().join("file"), "real").unwrap();
        let (executor, _slot, _) = connected(&runtime, builder, Arc::new(AllowAll));
        let source = "return (await tool.read({path:'file'})).unwrap();";
        let run = bounded(script(&executor, &runtime.agent, source.into(), false)).await;
        assert_eq!(run.output.value["result"]["value"], "custom");
    }

    #[tokio::test]
    async fn a_daemon_rejoins_scripts_but_not_the_ordinary_calls_they_issued() {
        rejoin(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn losing_only_the_daemons_input_detaches_its_scripts() {
        rejoin(true).await;
    }

    async fn rejoin(half_close: bool) {
        let runtime = TestRuntime::new().await;
        let root = runtime.root.path();
        let connector = ServingConnector::daemon(root, &root.join("daemon-spills"));
        let jobs = &runtime.jobs;
        let router = TargetRouter::connected(jobs, connector.clone(), Arc::new(AllowAll));
        let mut builder = reads();
        target_tools::exec(&mut builder).unwrap();
        let (entered, mut held) = tokio::sync::mpsc::unbounded_channel();
        builder
            .register::<skyhook_tools::arguments::Arguments>(
                "hold",
                "",
                ToolOptions::default().input().result::<serde_json::Value>(),
                crate::tests::serving(move |context, _| {
                    entered.send(context.job()).unwrap();
                    async move { context.receive().await }
                }),
            )
            .unwrap();
        let facts = Local::new(root.to_owned()).facts();
        let (executor, _slot) = script_executor(jobs.clone(), builder, router, facts);
        let launch = async |source: &str| {
            bounded(script(&executor, &runtime.agent, source.into(), true))
                .await
                .job
        };
        fs::write(root.join("file"), "before").unwrap();
        let first = launch(
            r#"
            const saved = (await tool.read({path:'file'})).unwrap().content;
            console.log(saved);
            const data = (await tool.hold()).unwrap();
            (await tool.write({path:'copy', content:data})).unwrap();
            return [saved, data.length];
        "#,
        )
        .await;
        let hold = bounded(held.recv()).await.unwrap();
        fs::write(root.join("file"), "after").unwrap();
        let second = launch(
            r#"
            const lost = await tool.exec({command:'sleep 60'});
            const fresh = (await tool.exec({command:'echo recovered'})).unwrap();
            return [lost.state, fresh.stdout.trim()];
        "#,
        )
        .await;
        bounded(async {
            while !connector.served().iter().any(|op| op.ends_with("Exec")) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        if half_close {
            connector.half_close.notify_one();
        } else {
            connector.cut();
        }
        let data = "x".repeat(5 * CHUNK_BYTES);
        jobs.send(hold, json!(data)).await.unwrap();
        let first_end = bounded(jobs.wait(first, true)).await.unwrap();
        assert_eq!(
            first_end.state,
            JobState::Completed,
            "{:?}",
            first_end.envelope
        );
        let output = first_end.output.unwrap();
        assert_eq!(output["console"], "before\n");
        assert_eq!(output["value"], json!(["before", data.len()]));
        assert_eq!(fs::read_to_string(root.join("copy")).unwrap(), data);
        assert_eq!(jobs.children(first, Page::First, 5).await.unwrap().len(), 3);
        let second_end = bounded(jobs.wait(second, true)).await.unwrap();
        assert_eq!(
            second_end.state,
            JobState::Completed,
            "{:?}",
            second_end.envelope
        );
        assert_eq!(
            second_end.output.unwrap()["value"],
            json!(["failed", "recovered"])
        );
        assert_eq!(connector.connects(), 2);
        assert_eq!(
            connector
                .served()
                .iter()
                .filter(|op| op.ends_with("Exec"))
                .count(),
            1
        );
        assert!(held.try_recv().is_err());

        let last = launch("await tool.hold();").await;
        let hold = bounded(held.recv()).await.unwrap();
        connector.restart();
        let failed = bounded(jobs.wait(last, true)).await.unwrap();
        assert_eq!(failed.state, JobState::Failed);
        jobs.send(hold, json!("finish")).await.unwrap();
        assert_eq!(
            bounded(jobs.wait(hold, true)).await.unwrap().state,
            JobState::Completed
        );
        assert!(held.try_recv().is_err());
    }

    #[tokio::test]
    async fn refused_script_reattachment_does_not_rule_out_effects() {
        use skyhook_base::failure::Effects;
        use skyhook_tools::diagnostic::{Cause, ConnectionFault, RequestEffects};

        let runtime = TestRuntime::new().await;
        let jobs = &runtime.jobs;
        let root = runtime.root.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let connector = ServingConnector::daemon(&root, &root.join("daemon-spills"));
        let router = TargetRouter::connected(jobs, connector.clone(), Arc::new(AllowAll));
        let facts = Local::new(root.clone()).facts();
        let (executor, _slot) = script_executor(jobs.clone(), reads(), router, facts);
        let source = r#"
            (await tool.write({path:'file', content:'saved'})).unwrap();
            console.log('done');
            await receive();
        "#;
        let launch = || bounded(script(&executor, &runtime.agent, source.into(), true));
        let job = launch().await.job;
        let live = jobs.output(job).await;
        bounded(async {
            while live.test_bytes("/result/console").as_deref() != Some(b"done\n") {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "saved");
        fs::rename(&root, runtime.root.path().join("moved")).unwrap();
        connector.cut();
        let failure = async |job| {
            let end = bounded(jobs.wait(job, true)).await.unwrap();
            assert_eq!(end.state, JobState::Failed);
            end.envelope.diagnostic.unwrap()
        };
        let resumed = failure(job).await;
        let initial = failure(launch().await.job).await;
        assert_matches!(
            initial.cause,
            Cause::Connection {
                fault: ConnectionFault::Refused,
                ..
            }
        );
        assert_eq!(resumed.cause, initial.cause);
        assert_eq!(initial.context.effects, Effects::NotStarted);
        assert_eq!(initial.context.request, RequestEffects::Unknown);
        assert_eq!(resumed.context.effects, Effects::Unknown);
        assert_eq!(resumed.context.request, RequestEffects::MayHaveExecuted);
    }

    #[tokio::test]
    async fn script_failure_leaves_launched_jobs_running() {
        let runtime = TestRuntime::new().await;
        let jobs = &runtime.jobs;
        let (entered, mut held) = tokio::sync::mpsc::unbounded_channel();
        let tools = || {
            let mut builder = ToolRegistryBuilder::default();
            let entered = entered.clone();
            builder
                .register::<skyhook_tools::arguments::Arguments>(
                    "hold",
                    "",
                    ToolOptions::default()
                        .background()
                        .input()
                        .result::<serde_json::Value>(),
                    crate::tests::serving(move |context, _| {
                        entered.send(context.job()).unwrap();
                        async move { context.receive().await }
                    }),
                )
                .unwrap();
            builder
        };
        let mut check = async |executor: &ToolExecutor, disconnect: Option<&ServingConnector>| {
            let source = r#"
                await tool.hold({bg:true});
                console.log('waiting');
                console.error('pending');
                await Promise.race([tool.hold(), receive()]);
                throw new Error('stop');
            "#;
            let launched = bounded(script(executor, &runtime.agent, source.into(), true)).await;
            let first = bounded(held.recv()).await.unwrap();
            let second = bounded(held.recv()).await.unwrap();
            assert_ne!(
                jobs.is_background(first).await.unwrap(),
                jobs.is_background(second).await.unwrap()
            );
            let live = jobs.output(launched.job).await;
            assert_eq!(live.test_bytes("/result/console").unwrap(), b"waiting\n");
            assert_eq!(live.test_bytes("/result/stderr").unwrap(), b"pending\n");

            match disconnect {
                Some(connector) => connector.cut(),
                None => jobs.send(launched.job, json!("throw")).await.unwrap(),
            }
            let ended = bounded(jobs.wait(launched.job, true)).await.unwrap();
            assert_eq!(ended.state, JobState::Failed);
            for job in [first, second] {
                jobs.send(job, json!("finish")).await.unwrap();
                let finished = bounded(jobs.wait(job, true)).await.unwrap();
                assert_eq!(finished.state, JobState::Completed);
            }
        };
        let router = TargetRouter::over(jobs, runtime.root.path(), Arc::new(AllowAll));
        let facts = router.root().known_facts().unwrap();
        let (local, _slot) = script_executor(jobs.clone(), tools(), router, facts);
        check(&local, None).await;
        let (remote, _slot, connector) = connected(&runtime, tools(), Arc::new(AllowAll));
        check(&remote, None).await;
        check(&remote, Some(&connector)).await;
    }

    #[tokio::test]
    async fn forced_script_cancellation_keeps_received_console() {
        let runtime = TestRuntime::new().await;
        let (executor, _slot, connector) =
            connected(&runtime, ToolRegistryBuilder::default(), Arc::new(AllowAll));
        let jobs = &runtime.jobs;
        let source = "console.log('waiting'); console.error('pending'); await receive();";
        let job = bounded(script(&executor, &runtime.agent, source.into(), true))
            .await
            .job;
        let live = jobs.output(job).await;
        bounded(async {
            while live.test_bytes("/result/stderr").as_deref() != Some(b"pending\n") {
                tokio::task::yield_now().await;
            }
        })
        .await;
        // The link cannot carry the cancellation to the root within its grace.
        connector
            .input_end
            .holding
            .store(true, std::sync::atomic::Ordering::SeqCst);
        jobs.cancel(job).await.unwrap();
        bounded(connector.input_end.entered.notified()).await;
        crate::tests::elapse(crate::job::tests::CANCELLATION_GRACE).await;
        let ended = bounded(jobs.wait(job, true)).await.unwrap();
        assert_eq!(ended.state, JobState::Cancelled);
        connector.input_end.permits.add_permits(1);
        // Include any cleanup queued when the watchdog dropped the console.
        bounded(jobs.supervisor().drain()).await;
        assert_eq!(live.test_bytes("/result/console").unwrap(), b"waiting\n");
        assert_eq!(live.test_bytes("/result/stderr").unwrap(), b"pending\n");
        assert_eq!(live.test_captures_complete(), Some(false));
    }

    #[tokio::test]
    async fn cancelling_a_connected_script_drains_consumed_reads() {
        let runtime = TestRuntime::new().await;
        let mut builder = ToolRegistryBuilder::default();
        target_tools::filesystem(&mut builder).unwrap();
        let (executor, _slot, connector) = connected(&runtime, builder, Arc::new(AllowAll));
        fs::write(runtime.root.path().join("file"), "x".repeat(1024)).unwrap();
        let jobs = &runtime.jobs;
        for (before, after) in [
            ("", "console.error('busy'); for (;;) {}"),
            ("const input = receive(); await sleep(0);", "await input;"),
        ] {
            let source = format!(
                r#"
                {before}
                const file = (await tool.read({{path:'file'}})).unwrap();
                console.log(file.content.length);
                {after}
            "#
            );
            // Neither the periodic flush nor the cancellation watchdog can fire.
            // Keep the paused runtime from idling while V8 and the store run on
            // other threads, bounding the test by real time instead.
            tokio::time::pause();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let run = async {
                let job = script(&executor, &runtime.agent, source, true).await.job;
                let live = jobs.output(job).await;
                while live.test_bytes("/result/console").as_deref() != Some(b"1024\n") {
                    tokio::task::yield_now().await;
                }
                jobs.cancel(job).await.unwrap();
                let ended = jobs.wait(job, true).await.unwrap();
                assert_eq!(ended.state, JobState::Cancelled);
                job
            };
            let mut run = std::pin::pin!(run);
            let job = std::future::poll_fn(|cx| {
                assert!(std::time::Instant::now() < deadline, "stalled: {after}");
                cx.waker().wake_by_ref();
                run.as_mut().poll(cx)
            })
            .await;
            tokio::time::resume();
            let children = jobs.children(job, Page::First, 2).await.unwrap();
            assert_eq!(children.len(), 1);
            assert_eq!(children[0].spec.tool, "read");
            assert_eq!(children[0].state, JobState::Completed);
            assert_eq!(connector.served(), ["Script"]);
        }
    }

    #[tokio::test]
    async fn cancelling_a_connected_script_stops_policy_checked_callbacks() {
        let runtime = TestRuntime::new().await;
        let mut builder = ToolRegistryBuilder::default();
        target_tools::filesystem(&mut builder).unwrap();
        let policy = RecordingPolicy::allowing();
        let (executor, _slot, connector) = connected(&runtime, builder, policy.clone());
        fs::write(runtime.root.path().join("file"), "contents").unwrap();
        connector.hold_reads();
        let source = "await Promise.all([tool.read({path:'file'}), receive()]);";
        let launched = bounded(script(&executor, &runtime.agent, source.into(), true)).await;
        connector.read_held().await;
        let read = policy
            .requests
            .lock()
            .unwrap()
            .iter()
            .find(|request| request.tool == "read")
            .unwrap()
            .clone();
        assert_eq!(read.parent, Some(launched.job));
        runtime.jobs.cancel(launched.job).await.unwrap();
        connector.call_cancelled().await;
        for job in [launched.job, read.job] {
            let ended = bounded(runtime.jobs.wait(job, true)).await.unwrap();
            assert_eq!(ended.state, JobState::Cancelled);
        }
    }
}
