//! Calls a connected root ran to completion and delivered to its script before
//! reporting them. Journal each batch in order, without launching work again.
use super::*;
use crate::session::{OutputRows, WrittenCapture};
use skyhook_display::session::RecordedRun;
use skyhook_root::script::Record;
use skyhook_tools::output::Presented;
use skyhook_tools::reads::Snapshot;

struct Call {
    spec: Arc<JobSpec>,
    run: RecordedRun,
    result: String,
    file: Option<WrittenCapture>,
}

impl Call {
    fn prepare(
        parent: JobId,
        location: &ExecutionLocation,
        record: Record,
    ) -> Result<Self, ToolError> {
        if record.arguments.contains_key("target") {
            return Err(ToolError::failed(
                "a delegated call cannot specify a target",
            ));
        }
        let tool = record.receipt.tool();
        let (result, snapshot) = record.receipt.into_saved();
        // Keep out counts the journal cannot store or use for paging.
        if let Some(Snapshot { file, head, .. }) = &snapshot
            && (file.extent.bytes > i64::MAX as u64
                || file.extent.newlines > file.extent.bytes
                || file.tail.len() as u64 > output::STREAM_TAIL_BYTES
                || head.len() as u64 > file.extent.bytes)
        {
            return Err(ToolError::failed("invalid delegated tool result"));
        }
        Ok(Self {
            spec: Arc::new(JobSpec {
                parent: Some(parent),
                origin: None,
                tool: tool.name().to_owned(),
                role: JobRole::Tool,
                name: None,
                arguments: Value::Object(record.arguments),
                output_schema: Some(tool.result_schema().clone()),
                accepts_input: false,
                background: false,
                location: location.clone(),
            }),
            run: RecordedRun {
                started: record.started,
                ended: record.ended,
            },
            result,
            file: snapshot.map(WrittenCapture::Snapshot),
        })
    }

    fn journal(self, job: JobId) -> (SessionEvent, OutputRows) {
        let created = SessionEvent::JobCreated {
            job,
            spec: self.spec,
            recorded: Some(self.run),
        };
        let output = OutputRows {
            run: Run(job, Invocation::default()),
            result: Some(self.result),
            captures_complete: true,
            inspection: false,
            fields: Vec::new(),
            staged: Vec::new(),
            files: self.file.into_iter().collect(),
            presented: Presented::new(),
        };
        (created, output)
    }
}

impl JobManager {
    pub(crate) async fn record_script_calls(
        &self,
        agent: AgentId,
        parent: JobId,
        location: ExecutionLocation,
        records: Vec<Record>,
    ) -> Result<(), ToolError> {
        if records.is_empty() {
            return Ok(());
        }
        let calls = records
            .into_iter()
            .map(|record| Call::prepare(parent, &location, record))
            .collect::<Result<Vec<_>, _>>()?;
        self.store()
            .commit_on([parent], Command::Journal, move |state| {
                state.job(parent)?;
                let jobs = state.jobs.next_ids(calls.len());
                let (entries, outputs): (_, Vec<_>) = jobs
                    .zip(calls)
                    .map(|(job, call)| {
                        let (event, output) = call.journal(job);
                        ((agent.clone(), event), Ok(output))
                    })
                    .unzip();
                Ok(Plan::journal(entries).saving(outputs))
            })
            .await
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::job::tests::{abandon, reopen, runtime};
    use crate::session::CaptureBytes;
    use serde_json::json;
    use skyhook_display::session::Page;
    use skyhook_tools::reads::Receipt;
    use skyhook_worker::op::{Extent, SkipReason, Skipped, SpilledStream};

    fn file(tool: &str, bytes: &[u8]) -> SpilledStream {
        SpilledStream {
            path: format!("/root/spills/{tool}").into(),
            extent: Extent::default().after(bytes),
            tail: Vec::new(),
        }
    }

    pub(in crate::job) async fn script(
        jobs: &JobManager,
        agent: &AgentId,
        location: &ExecutionLocation,
    ) -> JobLease<stage::Running> {
        let spec = JobSpec {
            role: JobRole::Script,
            location: location.clone(),
            ..crate::tests::job_spec("script")
        };
        jobs.test_running(agent, spec).await
    }

    fn call(arguments: Value, receipt: Receipt) -> Record {
        Record {
            arguments: arguments.as_object().unwrap().clone(),
            started: 42,
            ended: 55,
            receipt,
        }
    }

    pub(in crate::job) fn listings(paths: SpilledStream, matches: SpilledStream) -> [Record; 2] {
        let search = Receipt::Search {
            file: matches,
            skipped: vec![Skipped {
                path: "binary".into(),
                reason: SkipReason::Binary,
            }],
        };
        [
            call(json!({"pattern":"*"}), Receipt::Glob(paths)),
            call(json!({"pattern":"a"}), search),
        ]
    }

    impl JobManager {
        pub(crate) async fn test_recorded_listings(&self, agent: &AgentId) -> [JobId; 2] {
            let location = ExecutionLocation::root(".".into());
            let parent = script(self, agent, &location).await.into_test_id();
            let paths = json!(vec!["some/file"; 100]);
            let matches = json!({"some/file": vec!["1: match"; 100]});
            let calls = listings(
                file("glob", paths.to_string().as_bytes()),
                file("search", matches.to_string().as_bytes()),
            );
            self.record_script_calls(agent.clone(), parent, location, calls.into())
                .await
                .unwrap();
            self.test_finish(parent, json!({})).await;
            let jobs = self.children(parent, Page::First, 2).await.unwrap();
            [jobs[0].id, jobs[1].id]
        }
    }

    #[tokio::test]
    async fn recorded_script_children_reopen_claimed_with_their_root_snapshots() {
        reopen_batch(JobState::Completed).await;
        reopen_batch(JobState::Interrupted).await;
    }

    async fn reopen_batch(parent_state: JobState) {
        let (root, jobs, owner) = runtime().await;
        let delegate = JobSpec {
            role: JobRole::Agent,
            ..crate::tests::job_spec("agent")
        };
        let delegation = jobs.test_running(&owner, delegate).await;
        let delegate = delegation.id();
        let agent = jobs.test_install(delegate).await;
        let location = ExecutionLocation::root("/root/workspace".into());
        let script = script(&jobs, &agent, &location).await;
        let parent = script.id();
        let [glob, search] = listings(
            file("glob", br#"["a","b"]"#),
            file("search", br#"{"a":["1: a"]}"#),
        );
        // The positional wire must keep optional directory groups even after an omitted one.
        let calls = vec![
            call(
                json!({"path":"a"}),
                Receipt::Text {
                    file: file("read", &b"a\n".repeat(400)),
                    head: "a\n".repeat(256),
                },
            ),
            glob,
            search,
            call(
                json!({"path":"."}),
                Receipt::Directory {
                    entries: serde_json::from_value(
                        json!({"files": [], "directories": ["src"], "other": ["pipe"]}),
                    )
                    .unwrap(),
                },
            ),
            call(json!({"path":"b"}), Receipt::Inline("short".into())),
            call(
                json!({"pattern":"*"}),
                Receipt::Paths(vec!["z".into(), "a".into()]),
            ),
            call(
                json!({"pattern":"word"}),
                Receipt::Matches {
                    matches: [
                        ("z".into(), vec!["1: word".into()]),
                        ("a".into(), vec!["2: word".into()]),
                    ]
                    .into(),
                    skipped: vec![],
                },
            ),
        ];
        let record =
            |batch| jobs.record_script_calls(agent.clone(), parent, location.clone(), batch);
        let wire = rmp_serde::to_vec(&calls).unwrap();
        let decode = || skyhook_base::msgpack::decode::<Vec<Record>>(&wire).unwrap();
        let mut invalid = decode();
        invalid[1].arguments.insert("target".into(), Value::Null);
        assert!(record(invalid).await.is_err());
        // Counting a batch also changes the agent job, but not its queued reply.
        crate::job::tests::commit(&jobs, &agent, delegate, "reading").await;
        let mut observing = jobs.store().observe();
        let before = observing.snapshot.applied.get();
        record(decode()).await.unwrap();
        let mut settled = Vec::new();
        while let Ok(update) = observing.updates.try_recv() {
            settled.extend(observing.snapshot.apply(update).unheld);
        }
        assert_eq!(
            observing.snapshot.applied.get() - before,
            calls.len() as u64
        );
        let progress = |job: &JobFacts| job.child().unwrap().progress.tool_calls;
        assert_eq!(
            jobs.test_replay().entry(delegate, progress).await.unwrap(),
            1 + calls.len() as u64
        );
        let live = jobs.children(parent, Page::First, 10).await.unwrap();
        assert_eq!(live.len(), calls.len());
        assert_eq!(settled, live);
        if parent_state == JobState::Completed {
            for job in [parent, delegate] {
                jobs.test_finish(job, json!({})).await;
                jobs.test_claim(job).await.unwrap();
            }
        }
        abandon((script, delegation));
        let jobs = crate::tests::bounded(reopen(jobs, root.path())).await;
        assert_eq!(jobs.snapshot(parent).await.unwrap().state, parent_state);
        let reopened = jobs.children(parent, Page::First, 10).await.unwrap();
        assert_eq!(reopened, live);
        let reads = jobs.store().test_reads();
        for (index, (job, call)) in reopened.iter().zip(calls).enumerate() {
            assert_eq!(job.id.get(), parent.get() + 1 + index as u64);
            assert_eq!(job.agent, agent);
            assert_eq!(job.spec.tool, call.receipt.tool().name());
            assert_eq!(job.spec.location, location);
            assert_eq!(job.spec.arguments, Value::Object(call.arguments));
            assert_eq!(job.state, JobState::Completed);
            assert_eq!(
                job.timing,
                RunTiming::Took {
                    since: call.started,
                    until: call.ended
                }
            );
            assert!(!jobs.entry(job.id, JobFacts::unacknowledged).await.unwrap());
            let rows = reads.saved(Run(job.id, job.invocation)).unwrap();
            let product = rows.product.unwrap();
            assert!(product.captures_complete);
            let result = product.result.unwrap();
            if let Some(file) = call.receipt.file() {
                let [capture] = rows.captures.as_slice() else {
                    panic!("one captured field")
                };
                let CaptureBytes::Target(target) = &capture.bytes else {
                    panic!("root snapshot")
                };
                assert!(capture.referenced && target.route.is_empty());
                assert_eq!(&target.file, file);
            } else {
                assert!(rows.captures.is_empty());
            }
            let output = jobs.test_output(job.id).await;
            match call.receipt {
                Receipt::Inline(text) => assert_eq!(result["content"], text),
                Receipt::Directory { entries } => assert_eq!(result["entries"], json!(entries)),
                Receipt::Text { head, .. } => assert_eq!(
                    output.test_bytes("/result/content").unwrap(),
                    head.as_bytes()
                ),
                Receipt::Paths(paths) => assert_eq!(result["paths"], json!(paths)),
                Receipt::Matches { matches, .. } => {
                    assert_eq!(
                        result["matches"].to_string(),
                        serde_json::to_string(&matches).unwrap()
                    );
                    assert!(result.get("skipped").is_none());
                }
                Receipt::Glob(_) => assert_eq!(output.test_bytes("/result/paths"), Some(vec![])),
                Receipt::Search { skipped, .. } => assert_eq!(result["skipped"], json!(skipped)),
            }
        }
    }
}
