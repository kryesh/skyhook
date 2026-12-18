//! One owner for a job's cached presentation and the subscription that keeps it.
use skyhook_base::job::JobId;
use skyhook_display::{Inspected, Refusal};
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::task::AbortOnDropHandle;

/// A job's presented output with the files holding its fields, or why it could not
/// be loaded: the same failure loaded again is unchanged.
pub type LoadedOutput = Result<Inspected, Refusal>;

/// Subscriptions waiting on their first read at once; the cards shown first take the
/// slots.
pub const MAX_LOADS: usize = 6;

/// The outputs of the cards the window shows; the window bounds which those are.
#[derive(Default)]
pub struct OutputStore {
    entries: HashMap<JobId, OutputEntry>,
    /// Held by each subscription waiting on its first read, until that is handled.
    loads: Arc<()>,
}
#[derive(Default)]
struct OutputEntry {
    cached: Option<LoadedOutput>,
    /// What keeps it as the job goes on, from when it is asked for until the card is
    /// let go of.
    following: Option<AbortOnDropHandle<()>>,
}
/// A job's first read in flight, which holds its slot until its completion is handled.
pub struct OutputAttempt {
    job: JobId,
    _load: Arc<()>,
}
impl OutputStore {
    pub fn get(&self, job: &JobId) -> Option<&LoadedOutput> {
        self.entries.get(job)?.cached.as_ref()
    }
    /// Each job's output as loaded.
    pub fn loaded(&self) -> HashMap<JobId, LoadedOutput> {
        let loaded = self.entries.iter();
        loaded
            .filter_map(|(job, entry)| Some((*job, entry.cached.clone()?)))
            .collect()
    }
    fn following(&self, job: &JobId) -> bool {
        (self.entries.get(job)).is_some_and(|entry| entry.following.is_some())
    }
    /// The jobs among `shown` that nothing follows yet, in the order shown.
    pub fn wanted(&self, shown: &[JobId]) -> Vec<JobId> {
        let wanted = shown.iter().filter(|job| !self.following(job));
        wanted.copied().collect()
    }
    /// Let go of the outputs of jobs no longer `shown`, and what follows them.
    pub fn retain(&mut self, shown: impl Fn(&JobId) -> bool) {
        self.entries.retain(|job, _| shown(job));
    }
    /// A slot for `job`'s first read, none while every slot is taken or something
    /// follows it already.
    pub fn begin(&mut self, job: JobId) -> Option<OutputAttempt> {
        if Arc::strong_count(&self.loads) > MAX_LOADS || self.following(&job) {
            return None;
        }
        let _load = self.loads.clone();
        Some(OutputAttempt { job, _load })
    }
    /// `job` is followed by `following` until its card is let go of.
    pub fn follow(&mut self, job: JobId, following: AbortOnDropHandle<()>) {
        self.entries.entry(job).or_default().following = Some(following);
    }
    /// Install a first read. Returns the job when its shown output changed.
    pub fn complete(&mut self, attempt: OutputAttempt, output: LoadedOutput) -> Option<JobId> {
        let entry = self.entries.entry(attempt.job).or_default();
        install(entry, output).then_some(attempt.job)
    }
    /// Install what a subscription read since, unless its card was let go of. Returns
    /// the job when its shown output changed.
    pub fn followed(&mut self, job: JobId, output: LoadedOutput) -> Option<JobId> {
        install(self.entries.get_mut(&job)?, output).then_some(job)
    }
}

/// Whether installing `output` changed what `entry` shows.
fn install(entry: &mut OutputEntry, output: LoadedOutput) -> bool {
    let changed = entry.cached.as_ref() != Some(&output);
    entry.cached = Some(output);
    changed
}

/// A store holding exactly these outputs, as if each had loaded.
impl FromIterator<(JobId, LoadedOutput)> for OutputStore {
    fn from_iter<I: IntoIterator<Item = (JobId, LoadedOutput)>>(outputs: I) -> Self {
        let entries = outputs.into_iter().map(|(job, output)| {
            let entry = OutputEntry {
                cached: Some(output),
                following: None,
            };
            (job, entry)
        });
        Self {
            entries: entries.collect(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tool_view::tests::view;
    use serde_json::json;

    impl OutputAttempt {
        pub(crate) fn job(&self) -> JobId {
            self.job
        }
    }

    impl OutputStore {
        /// How many loads are in flight.
        pub(crate) fn loading(&self) -> usize {
            Arc::strong_count(&self.loads) - 1
        }
    }

    fn job() -> JobId {
        JobId::new(1).unwrap()
    }
    fn value(s: &str) -> LoadedOutput {
        Ok(skyhook_display::Inspected {
            view: view(json!({"result": s})),
            files: Vec::new(),
            next_byte: None,
        })
    }
    /// What a job's subscription reads is kept, a read equal to it does not repaint,
    /// a failure is shown, and a followed job is not asked for again until its card is
    /// let go of.
    #[tokio::test]
    async fn reads_are_kept_equal_ones_do_not_repaint_and_errors_are_shown() {
        let mut store = OutputStore::default();
        let first = store.begin(job()).unwrap();
        let following = tokio::spawn(std::future::pending());
        store.follow(job(), AbortOnDropHandle::new(following));
        assert!(store.begin(job()).is_none() && store.wanted(&[job()]).is_empty());
        assert_eq!(store.complete(first, value("cached")), Some(job()));
        assert!(store.followed(job(), value("cached")).is_none());
        assert_eq!(store.get(&job()), Some(&value("cached")));
        let failure = |message| -> LoadedOutput {
            Err(Refusal::Said(
                skyhook::tool::ToolError::failed(message).to_string(),
            ))
        };
        assert_eq!(store.followed(job(), failure("unavailable")), Some(job()));
        assert_eq!(store.get(&job()), Some(&failure("unavailable")));
        // The same failure again does not repaint; another does.
        assert!(store.followed(job(), failure("unavailable")).is_none());
        assert_eq!(store.followed(job(), failure("gone")), Some(job()));
        store.retain(|_| false);
        assert_eq!(store.wanted(&[job()]), [job()]);
        assert!(store.followed(job(), value("gone")).is_none());
    }
}
