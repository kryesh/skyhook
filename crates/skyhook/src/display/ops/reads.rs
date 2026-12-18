//! What a viewer reads of its session beside observing it.
use crate::agent::{HarnessError, SessionHandle};
use crate::display::local::Viewer;
use crate::job::PresentedOutput;
use skyhook_base::job::JobId;
use skyhook_display::job::{Ended, JobEnvelope, JobRole};
use skyhook_display::session::Page;
use skyhook_display::{
    AgentGrants, Blob, ChildPage, Grants, Inspected, Load, Loaded, Outcome, Outline, Outlined,
    Output, Read, Title, Want, shown,
};
use skyhook_display::{Perform, Refusal};
use std::collections::VecDeque;

/// Children a parent's page holds.
const CHILD_PAGE: usize = 16;

/// Child pages a load reads under the scripts it shows, nearest first.
const FAMILY_PAGES: usize = 32;

impl Perform<Viewer> for Outline {
    async fn perform(self, on: &Viewer) -> Result<Outlined, Refusal> {
        let session = on.session();
        let outlined = async {
            let agents = session.store().agents().await?;
            let owners = agents.agents.iter();
            let owners = owners.filter_map(|agent| agent.outline.owner_job);
            let owners = session.jobs().views(owners.collect()).await?;
            Ok::<_, HarnessError>(Outlined { agents, owners })
        };
        Ok(outlined.await?)
    }
}

impl Perform<Viewer> for skyhook_display::JobViews {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        Ok(on
            .session()
            .jobs()
            .views(self.0)
            .await
            .map_err(HarnessError::from)?)
    }
}

impl Perform<Viewer> for skyhook_display::JobRows {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        let rows = on
            .session()
            .jobs()
            .roots(self.agent, self.sorted, self.count);
        Ok(rows.await.map_err(HarnessError::from)?)
    }
}

impl Perform<Viewer> for skyhook_display::Replies {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        Ok(on.session().store().replies(self.0).await?)
    }
}

impl Perform<Viewer> for Blob {
    async fn perform(self, on: &Viewer) -> Result<serde_bytes::ByteBuf, Refusal> {
        let bytes = on.session().store().blob(self.blob).await?;
        Ok(serde_bytes::ByteBuf::from(bytes))
    }
}

impl Perform<Viewer> for Load {
    async fn perform(self, on: &Viewer) -> Result<Loaded, Refusal> {
        Ok(load(on.session(), self).await?)
    }
}

async fn load(session: &SessionHandle, load: Load) -> Result<Loaded, HarnessError> {
    let Load {
        agent,
        want,
        page: size,
        list,
    } = load;
    let (read, jobs, parents) = match want {
        Want::Transcript(page) => {
            let read = session.store().transcript(&agent, page, size).await?;
            transcribed(session, page, read).await?
        }
        Want::TranscriptAt(record) => {
            let (page, read) = session.store().transcript_at(&agent, record, size).await?;
            transcribed(session, page, read).await?
        }
        Want::Requests(sorted) => {
            let page = sorted.keys(|at| at.request);
            let (requests, next) = session.store().requests(&agent, sorted, list).await?;
            (Read::Requests(page, requests, next), Vec::new(), Vec::new())
        }
        Want::Roots(sorted) => {
            let page = sorted.keys(|at| at.job);
            let (jobs, next) = session.jobs().roots(agent, sorted, list).await?;
            (Read::Roots(page, next), jobs, Vec::new())
        }
        Want::Children(parents) => (Read::Children, Vec::new(), parents),
    };
    let children = families(session, &jobs, parents).await?;
    Ok(Loaded {
        read,
        jobs,
        children,
    })
}

/// A load of transcript `page`, `read`, with the jobs its records show.
async fn transcribed(
    session: &SessionHandle,
    page: Page<u64>,
    read: skyhook_display::session::TranscriptPage,
) -> Result<(Read, Vec<JobEnvelope>, Vec<(JobId, Option<JobId>)>), HarnessError> {
    let named = read.records.iter().flat_map(|record| shown(record));
    let jobs = session.jobs().views(named.collect()).await?;
    Ok((Read::Transcript(page, Box::new(read)), jobs, Vec::new()))
}

/// The children of each parent in `parents` after its key, and of each script among
/// `jobs`, with theirs, a page each, [`FAMILY_PAGES`] at most.
async fn families(
    session: &SessionHandle,
    jobs: &[JobEnvelope],
    parents: Vec<(JobId, Option<JobId>)>,
) -> Result<Vec<ChildPage>, HarnessError> {
    let scripts = |jobs: &[JobEnvelope]| -> Vec<(JobId, Option<JobId>)> {
        let scripts = jobs.iter().filter(|job| job.spec.role == JobRole::Script);
        scripts.map(|job| (job.id, None)).collect()
    };
    let mut parents: VecDeque<_> = parents.into_iter().chain(scripts(jobs)).collect();
    let mut pages = Vec::new();
    while pages.len() < FAMILY_PAGES
        && let Some((parent, after)) = parents.pop_front()
    {
        let page = after.map_or(Page::First, Page::After);
        let read = (session.jobs()).children(parent, page, CHILD_PAGE).await?;
        let more = read.len() == CHILD_PAGE;
        parents.extend(scripts(&read));
        pages.push(ChildPage {
            parent,
            after,
            jobs: read,
            more,
        });
    }
    Ok(pages)
}

impl Perform<Viewer> for Grants {
    async fn perform(self, on: &Viewer) -> Result<AgentGrants, Refusal> {
        let session = on.session();
        let root = self.agent == *session.root_agent();
        let sent = on
            .facts()
            .catalog
            .modes
            .iter()
            .filter(|(name, _)| root && session.changes_mode(name))
            .map(|(name, mode)| (name.clone(), mode.root_grants.clone()));
        Ok(AgentGrants {
            running: session.agent_capabilities(&self.agent),
            sent: sent.collect(),
        })
    }
}

impl Perform<Viewer> for Title {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        Ok(on.session().store().title().await?)
    }
}

impl Perform<Viewer> for Outcome {
    async fn perform(self, on: &Viewer) -> Result<Ended, Refusal> {
        let ended = on.session().jobs().ended(self.job).await;
        Ok(ended.map_err(HarnessError::from)?)
    }
}

impl Perform<Viewer> for Output {
    async fn perform(self, on: &Viewer) -> Result<Self::Reply, Refusal> {
        inspected(on.session(), self).await
    }
}

/// What `output` reads of `session`'s job output, as a viewer reads it: what the root
/// holds of it read there, and a read the root left unanswered answered why.
pub(in crate::display) async fn inspected(
    session: &SessionHandle,
    output: Output,
) -> Result<Inspected, Refusal> {
    let reach = session.viewer_reach();
    let read = session
        .inspect_output_with_captures(output.into(), &reach)
        .await;
    let read = read.map_err(|error| match reach.unanswered() {
        Some(unreached) => unreached.into(),
        None => Refusal::Said(error.to_string()),
    });
    PresentedOutput::into_inspection(read?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::local::Sessions;
    use crate::display::local::tests::new;
    use crate::launch::tests::{hosting, moded, skyhook};
    use crate::tests::bounded;
    use skyhook_display::job::JobEnd;
    use skyhook_display::product::RootMode;

    /// A job's outcome answers once the job has ended, however it ended, and again of
    /// one the session has let go of since, in this process or across a connection.
    #[tokio::test]
    async fn a_jobs_outcome_answers_once_it_ended_and_after_the_session_let_go_of_it() {
        use crate::display::local::tests::sessions;
        use crate::display::ops::prompts::tests::next;
        use crate::display::serve::tests::{joined, wired};
        use skyhook_display::session::RuntimeEvent;
        use skyhook_display::{Interrupt, Scripted, StartScript};
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &local).await;
        for viewer in [crate::display::Viewer::Local(local.clone()), across] {
            let mut updates = bounded(viewer.observe()).await.unwrap().updates;
            let start = |source: &str| {
                let source = source.to_owned();
                bounded(viewer.call(StartScript { source }))
            };
            let Scripted { job } = start("await sleep(60000);").await.unwrap();
            let outcome = tokio::spawn({
                let viewer = viewer.clone();
                async move { viewer.call(Outcome { job }).await }
            });
            bounded(viewer.call(Interrupt)).await.unwrap();
            let cancelled = bounded(outcome).await.unwrap().unwrap();
            assert_eq!(cancelled.end, JobEnd::Cancelled);
            for (source, end) in [
                ("return 1;", JobEnd::Completed),
                ("throw 1;", JobEnd::Failed),
            ] {
                let Scripted { job } = start(source).await.unwrap();
                assert_eq!(
                    bounded(viewer.call(Outcome { job })).await.unwrap().end,
                    end
                );
                let unheld = |event| match event {
                    RuntimeEvent::JobsUnheld(jobs) => jobs.contains(&job).then_some(()),
                    _ => None,
                };
                next(&mut updates, unheld).await;
                assert_eq!(
                    bounded(viewer.call(Outcome { job })).await.unwrap().end,
                    end
                );
            }
        }
        local.session().shutdown().await.unwrap();
    }

    /// A root whose mode switches is offered its product's every mode, and one whose mode
    /// is fixed its default alone: the catalog lists those, the grants count those, and
    /// an opening or a message naming another names an unknown mode.
    #[tokio::test]
    async fn a_root_is_offered_and_sent_in_the_modes_it_runs_in() {
        use crate::display::local::tests::{catalog, opening};
        use skyhook_display::Opening;
        let root = tempfile::tempdir().unwrap();
        for (root_mode, offered) in [(RootMode::Switchable, true), (RootMode::Fixed, false)] {
            let (startup, other) = moded(root.path(), root_mode);
            let sessions = Sessions::own(skyhook(), startup, hosting(root.path()));
            let catalog = catalog(&sessions).await;
            assert_eq!(catalog.catalog.modes.contains_key(&other), offered);
            let mut named = opening(&sessions).await;
            if let Opening::New { mode, .. } = &mut named {
                *mode = Some(other.clone());
            }
            let opened = bounded(sessions.open(named)).await;
            let unknown = (!offered).then(|| Refusal::UnknownMode(other.clone()));
            assert_eq!(opened.as_ref().err(), unknown.as_ref(), "{root_mode:?}");
            if let Ok(viewer) = opened {
                viewer.session().shutdown().await.unwrap();
            }
            let viewer = new(&sessions).await;
            let agent = viewer.facts().root.clone();
            let grants = bounded(viewer.call(Grants { agent })).await.unwrap();
            assert_eq!(grants.sent.contains_key(&other), offered, "{root_mode:?}");
            let session = viewer.session();
            let sent = session.selection(None, Some(&other)).err();
            assert_eq!(sent.is_none(), offered, "{root_mode:?}");
            session.shutdown().await.unwrap();
        }
    }
}
