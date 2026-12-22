//! Durable, exclusive child-agent progress, which the job fold counts.
//!
//! Count committed assistant messages, not requests/usage (which include retries and
//! compaction), and owned job creations, not assistant tool-call blocks (which miss
//! calls launched inside scripts). Retained resumes keep the same agent identity.

use skyhook_base::job::JobId;
use skyhook_display::session::{StateJob, StateJobKind};

/// Unfinished job `id` as the state of the agent it belongs to shows it, which runs on `own`.
pub(super) fn active_job(
    id: JobId,
    jobs: &super::Jobs,
    capabilities: &skyhook_display::tool::policy::CapabilitySet,
    own: &skyhook_config::target::TargetRef,
    now_millis: i64,
) -> StateJob {
    let entry = jobs.get(id).expect("an active job is held");
    StateJob {
        job: id,
        kind: match entry.child() {
            Some(child) => StateJobKind::Agent {
                progress: child.progress,
                agents: agents_under(child, jobs),
            },
            None => StateJobKind::Tool {
                tool: entry.spec.tool.clone(),
            },
        },
        name: entry.spec.name.clone(),
        state: entry.state().presented(),
        target: capabilities
            .visible_target(&entry.spec.location.target)
            .filter(|target| *target != own)
            .cloned(),
        age_seconds: u64::try_from(now_millis.saturating_sub(entry.created_at_millis)).unwrap_or(0)
            / 1_000,
    }
}

/// How many unfinished agents work under `child`, at any depth. They follow agent ownership,
/// not job parentage: a script launches agents on its owner's behalf.
fn agents_under(child: &super::entry::Child, jobs: &super::Jobs) -> u64 {
    let owned = child.agent.iter().flat_map(|agent| jobs.unfinished(agent));
    owned
        .filter_map(|(_, entry)| entry.child())
        .map(|child| 1 + agents_under(child, jobs))
        .sum()
}

#[cfg(test)]
mod tests {
    use crate::job::*;
    use skyhook_config::target::TargetRef;
    use skyhook_display::provider::protocol::AssistantItem;
    use skyhook_display::session::{Message, StateJob, StateJobKind};
    use skyhook_display::tool::policy::Capability;
    use tokio::sync::Notify;

    fn progress_of(job: &StateJob) -> Option<AgentProgress> {
        match job.kind {
            StateJobKind::Agent { progress, .. } => Some(progress),
            StateJobKind::Tool { .. } => None,
        }
    }

    fn location(target: &str) -> ExecutionLocation {
        ExecutionLocation::named(target.parse().unwrap(), format!("/{target}/work").into())
    }

    async fn started(jobs: &JobManager, agent: &AgentId, owner: JobId, target: &str) {
        let event = crate::session::tests::child_started(Some(owner), location(target));
        jobs.test_append(agent.clone(), event).await;
    }

    async fn committed(jobs: &JobManager, agent: &AgentId) {
        let message = Message::Assistant(vec![AssistantItem::text("answer", 0, "done")]);
        jobs.test_append(agent.clone(), SessionEvent::MessageCommitted { message })
            .await;
    }

    fn snapshot(jobs: &JobManager, owner: &AgentId) -> Vec<StateJob> {
        let capabilities = [Capability::Targets].into_iter().collect();
        jobs.active_states(owner, &capabilities, &TargetRef::Root, i64::MAX)
    }

    fn agent_spec(parent: Option<JobId>, target: &str) -> JobSpec {
        JobSpec {
            parent,
            role: JobRole::Agent,
            location: location(target),
            ..crate::tests::job_spec("delegate")
        }
    }

    fn progress(turns: u64, tool_calls: u64) -> Option<AgentProgress> {
        Some(AgentProgress { turns, tool_calls })
    }

    fn agent(turns: u64, tool_calls: u64, agents: u64) -> StateJobKind {
        let progress = AgentProgress { turns, tool_calls };
        StateJobKind::Agent { progress, agents }
    }

    #[tokio::test]
    async fn active_progress_is_exclusive_beside_the_count_of_agents_under_it() {
        let session = crate::tests::TestRuntime::new().await;
        let (jobs, root) = (session.jobs.clone(), session.agent.clone());
        let child = root.child(1);
        let grandchild = child.child(1);
        let great_grandchild = grandchild.child(1);
        let delegated = jobs.test_lease(&root, agent_spec(None, "child")).await;
        let ordinary = jobs
            .test_lease(&root, crate::tests::job_spec("agent"))
            .await;
        // Even queued agents without AgentStarted have zero counters; tools do not.
        let initial = snapshot(&jobs, &root);
        assert_eq!(initial[0].kind, agent(0, 0, 0));
        assert_eq!(progress_of(&initial[1]), None);
        started(&jobs, &child, delegated.id(), "child").await;
        committed(&jobs, &child).await;
        committed(&jobs, &child).await;
        committed(&jobs, &root).await; // Not child progress.
        let script = jobs
            .test_lease(&child, crate::tests::job_spec("script"))
            .await;
        let spec = JobSpec {
            parent: Some(script.id()),
            ..crate::tests::job_spec("exec")
        };
        let nested = jobs.test_lease(&child, spec).await;
        jobs.test_finish(nested.id(), Value::Null).await;
        let delegated_again = jobs
            .test_lease(&child, agent_spec(Some(script.id()), "grandchild"))
            .await;
        started(&jobs, &grandchild, delegated_again.id(), "grandchild").await;
        committed(&jobs, &grandchild).await;
        let deepest = jobs
            .test_lease(&grandchild, agent_spec(None, "deepest"))
            .await;
        started(&jobs, &great_grandchild, deepest.id(), "deepest").await;
        committed(&jobs, &great_grandchild).await;
        let _leaf = jobs
            .test_create(&great_grandchild, crate::tests::job_spec("read"))
            .await;
        let terminal = jobs.test_lease(&child, agent_spec(None, "child")).await;
        jobs.test_finish(terminal.id(), Value::Null).await;

        // Agents under it are counted at any depth, and only its own turns and calls: a
        // script, a nested exec, and two agent jobs.
        let state = snapshot(&jobs, &root);
        assert_eq!(state.len(), 2);
        assert_eq!(
            (state[0].job, state[1].job),
            (delegated.id(), ordinary.id())
        );
        assert_eq!(state[0].kind, agent(2, 4, 2));
        assert_eq!(state[1].target, None);
        // An agent a script launched is its owner's own job.
        let under = snapshot(&jobs, &child);
        assert_eq!(
            under.iter().map(|job| job.job).collect::<Vec<_>>(),
            [script.id(), delegated_again.id()]
        );
        assert_eq!(under[1].kind, agent(1, 1, 1));
        assert_eq!(under[1].state, JobState::Queued); // Approval stays host-only.
        // A target shows only to an agent that sees targets, and only another than its own.
        let named: TargetRef = "child".parse().unwrap();
        assert_eq!(state[0].target.as_ref(), Some(&named));
        let targets = [Capability::Targets].into_iter().collect();
        for (capabilities, own) in [
            (targets, &named),
            (CapabilitySet::default(), &TargetRef::Root),
        ] {
            let shown = jobs.active_states(&root, &capabilities, own, 0);
            assert_eq!((&shown[0].target, shown[0].age_seconds), (&None, 0));
        }
    }

    #[tokio::test]
    async fn progress_survives_retained_resume_and_replay() {
        let session = crate::tests::TestRuntime::new().await;
        let (jobs, root) = (session.jobs.clone(), session.agent.clone());
        let child = root.child(1);
        let spec = JobSpec {
            accepts_input: true,
            ..agent_spec(None, "child")
        };
        let delegated = jobs.test_lease(&root, spec).await;
        started(&jobs, &child, delegated.id(), "child").await;
        let turn = async |jobs: JobManager, child: AgentId| {
            committed(&jobs, &child).await;
            let tool = jobs
                .test_lease(&child, crate::tests::job_spec("read"))
                .await;
            jobs.test_finish(tool.id(), Value::Null).await;
        };
        turn(jobs.clone(), child.clone()).await;
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let turned = Arc::new(Notify::new());
        let handler: ResumeHandler = Arc::new({
            let (jobs, child) = (jobs.clone(), child.clone());
            let (release, turned) = (release.clone(), turned.clone());
            move |_, _| {
                let (jobs, child) = (jobs.clone(), child.clone());
                let (release, turned) = (release.clone(), turned.clone());
                Box::pin(async move {
                    turn(jobs, child).await;
                    turned.notify_one();
                    release.acquire().await.unwrap().forget();
                    Ok(ToolOutput::default().into())
                })
            }
        });
        jobs.test_resume_with(delegated.id(), handler);
        let turns = |jobs: &[StateJob]| progress_of(&jobs[0]).map(|progress| progress.turns);
        assert_eq!(turns(&snapshot(&jobs, &root)), Some(1));
        jobs.test_finish(delegated.id(), Value::Null).await;
        assert!(snapshot(&jobs, &root).is_empty());
        jobs.send(delegated.id(), Value::Null).await.unwrap();
        crate::tests::bounded(turned.notified()).await;
        let resumed = progress_of(&snapshot(&jobs, &root)[0]);
        assert_eq!(resumed, progress(2, 2));
        release.add_permits(1);
        crate::tests::bounded(jobs.wait(delegated.id(), true))
            .await
            .unwrap();

        let restored = jobs.test_replay();
        // Completed agents remain omitted after replay, but retain progress for resumption.
        assert!(snapshot(&restored, &root).is_empty());
        let retained = restored.facts(|jobs| jobs.get(delegated.id())?.child().map(|c| c.progress));
        assert_eq!(retained, progress(2, 2));
    }
}
