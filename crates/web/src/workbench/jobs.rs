//! A job as the jobs table shows it: a row of its agent's list, read a page at a time in
//! the order a column sorts them, or of the jobs running now.
use std::collections::HashMap;
use std::sync::Arc;

use skyhook_base::job::JobId;
use skyhook_display::identity::AgentId;
use skyhook_display::job::{JobEnvelope, Nested};
use skyhook_display::session::ObservationSnapshot;
use skyhook_display::{Direction, JobColumn, JobValue, SortedRow};

use crate::conversation::Window;

use super::Listed;

/// Whether `job` is of `agent`'s list: its own, nesting under no parent.
pub fn listed(job: &JobEnvelope, agent: &AgentId) -> bool {
    job.agent == *agent && !job.spec.nests()
}

/// The Running filter reads only the observation. A parent stays resident as long as
/// any descendant does, so a call that outlives its script still has its context.
#[derive(Default, PartialEq)]
pub struct Running {
    pub roots: Vec<JobEnvelope>,
    children: HashMap<JobId, Vec<JobId>>,
}

impl Running {
    pub fn new(live: &ObservationSnapshot, agent: &AgentId) -> Self {
        let mut held = Self::default();
        // Children have higher ids. Visit them first to keep just their ancestors.
        for job in live.jobs.values().rev().filter(|job| job.agent == *agent) {
            if !job.running() && !held.children.contains_key(&job.id) {
                continue;
            }
            if let Some(parent) = job.spec.parent.filter(|_| job.spec.nests()) {
                held.children.entry(parent).or_default().push(job.id);
            } else {
                held.roots.push(job.clone());
            }
        }
        held.roots.reverse();
        for children in held.children.values_mut() {
            children.reverse();
        }
        held
    }

    pub fn has_active_calls(&self, job: JobId) -> bool {
        self.children.contains_key(&job)
    }

    /// Sort only the roots, as the All filter's source does.
    pub fn sorted(
        &self,
        column: JobColumn,
        direction: Direction,
    ) -> impl Iterator<Item = &JobEnvelope> {
        let mut roots: Vec<_> = self
            .roots
            .iter()
            .map(|job| (job.position(column), job))
            .collect();
        roots.sort_unstable_by(|(a, _), (b, _)| JobEnvelope::compare(a, b, direction));
        roots.into_iter().map(|(_, job)| job)
    }
}

impl Listed<JobEnvelope> {
    /// Only live durations can advance with the snapshot. Remove their old
    /// positions before searching the remaining (fixed) order, then place even
    /// those previously outside the prefix. Keep the boundary's duration and ID.
    pub fn elapsed(&mut self, now: i64, active: &Running) -> bool {
        let JobColumn::Took(previous) = self.column else {
            return false;
        };
        if previous == now {
            return false;
        }
        let running = active.roots.iter().filter(|job| job.running());
        let mut changed = false;
        for job in running.clone() {
            changed |= self.rows.shift_remove(&job.id).is_some();
        }
        self.column = JobColumn::Took(now);
        if let Some(end) = &mut self.next
            && let JobValue::Took { now: at, .. } = &mut end.value
        {
            *at = now;
        }
        for job in running {
            changed |= self.moved(job.clone());
        }
        changed
    }
}

/// What to draw below a root, without changing the root list or its cursor.
pub enum Families<'a> {
    All(&'a Window),
    Running(&'a Running),
}

#[derive(Clone, PartialEq)]
pub enum Line {
    Job {
        job: Arc<JobEnvelope>,
        indent: usize,
    },
    More {
        parent: JobId,
        indent: usize,
        after: Option<JobId>,
    },
}

impl Families<'_> {
    pub fn rows<'a>(
        &self,
        live: &ObservationSnapshot,
        roots: impl Iterator<Item = &'a JobEnvelope>,
    ) -> Vec<Line> {
        let mut rows = Vec::new();
        for root in roots {
            self.push(live, root, 0, &mut rows);
        }
        rows
    }

    fn push(
        &self,
        live: &ObservationSnapshot,
        job: &JobEnvelope,
        depth: usize,
        rows: &mut Vec<Line>,
    ) {
        let nested = Nested::at(depth);
        rows.push(Line::Job {
            job: Arc::new(job.clone()),
            indent: nested.indent,
        });
        if !nested.children {
            return;
        }
        let (calls, more) = match self {
            Self::All(window) => window.children(job),
            Self::Running(active) => (
                active.children.get(&job.id).map_or(&[][..], Vec::as_slice),
                false,
            ),
        };
        for id in calls {
            let child = match self {
                Self::All(window) => window.job(live, *id),
                Self::Running(_) => live.jobs.get(id),
            };
            if let Some(child) = child {
                self.push(live, child, depth + 1, rows);
            }
        }
        if more {
            rows.push(Line::More {
                parent: job.id,
                indent: Nested::at(depth + 1).indent,
                after: calls.last().copied(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::tests::{job, root, transition};

    use skyhook_display::ChildPage;
    use skyhook_display::job::{JobRole, JobState, RunTiming};
    use skyhook_display::session::ConversationPage;

    fn issued(id: u64, parent: u64, state: JobState) -> JobEnvelope {
        let mut call = job(id, 1, "call");
        let spec = Arc::make_mut(&mut call.spec);
        spec.parent = JobId::new(parent).ok();
        spec.origin = None;
        if state != JobState::Completed {
            call.timing = RunTiming::Unstarted;
            transition(&mut call, state, 100);
        }
        call
    }

    /// Running shows only active calls and their path, including a script outlived by
    /// its calls. A model call under the agent's own job starts a separate family.
    #[test]
    fn the_running_filter_keeps_active_branches_in_root_order() {
        let mut live = ObservationSnapshot::default();
        let mut model = job(7, 1, "model");
        Arc::make_mut(&mut model.spec).parent = JobId::new(1).ok();
        transition(&mut model, JobState::Running, 100);
        let mut other = model.clone();
        other.id = JobId::new(8).unwrap();
        other.agent = AgentId::root(skyhook_display::identity::SessionId::from_bytes([1; 16]));
        for call in [
            job(1, 1, "script"),
            issued(2, 1, JobState::Completed),
            issued(3, 1, JobState::Running),
            issued(4, 2, JobState::WaitingInput),
            issued(5, 1, JobState::Queued),
            issued(6, 1, JobState::Pending),
            model,
            other,
        ] {
            live.jobs.insert(call.id, call);
        }
        let active = Running::new(&live, &root());
        assert_eq!(active.roots.len(), 2);
        let roots = active.sorted(JobColumn::Number, Direction::Descending);
        let rows = Families::Running(&active)
            .rows(&live, roots)
            .into_iter()
            .map(|line| {
                let Line::Job { job, indent } = line else {
                    panic!("Running is not paged")
                };
                (job.id.get(), indent)
            })
            .collect::<Vec<_>>();
        assert_eq!(rows, [(7, 0), (1, 0), (2, 1), (4, 2), (3, 1)]);
    }

    /// A script can finish first, so elapsed and finished times compete in Running too.
    #[test]
    fn both_filters_measure_the_same_families_at_one_instant() {
        use crate::workbench::Reading;
        let mut unstarted = job(1, 1, "script");
        unstarted.state = JobState::Cancelled;
        unstarted.timing = RunTiming::Unstarted;
        let mut finished = job(3, 1, "script");
        finished.timing = RunTiming::Took {
            since: 10,
            until: 50,
        };
        let running = issued(5, 0, JobState::Running);
        let mut tied = running.clone();
        tied.id = JobId::new(6).unwrap();
        let active = Running {
            roots: vec![unstarted, finished, running, tied],
            ..Running::default()
        };
        for (column, ascending) in [
            (JobColumn::Took(120), [1, 5, 6, 3]),
            (JobColumn::State, [1, 3, 5, 6]),
        ] {
            for direction in [Direction::Ascending, Direction::Descending] {
                let mut expected = ascending;
                if direction == Direction::Descending {
                    expected.reverse();
                }
                let mut held = None;
                Reading::first(column, direction).answered(&mut held, active.roots.clone(), None);
                let list = held.unwrap();
                assert_eq!(
                    list.rows().map(|j| j.id.get()).collect::<Vec<_>>(),
                    expected
                );
                assert!(list.rows().eq(active.sorted(column, direction)));
            }
        }
        // Advancing past 40ms brings both unseen running jobs above the
        // continuation, without changing the duration the server seeks past.
        let mut held = None;
        let column = JobColumn::Took(120);
        let first = active.roots[1].clone();
        Reading::first(column, Direction::Descending).answered(
            &mut held,
            vec![first.clone()],
            Some(first.position(column)),
        );
        let mut list = held.unwrap();
        // A restart can need fresh approval after starting its clock.
        let mut live = ObservationSnapshot::default();
        for mut job in active.roots.into_iter().skip(2) {
            transition(&mut job, JobState::Pending, 130);
            live.jobs.insert(job.id, job);
        }
        let approving = Running::new(&live, &root());
        list.elapsed(160, &approving);
        assert_eq!(
            list.rows().map(|j| j.id.get()).collect::<Vec<_>>(),
            [6, 5, 3]
        );
        assert_eq!(list.next, Some(first.position(JobColumn::Took(160))));
    }

    #[test]
    fn each_script_continues_before_its_next_sibling_and_follows_its_own_live_job() {
        let mut live = ObservationSnapshot::default();
        let mut parent = job(1, 1, "script");
        Arc::make_mut(&mut parent.spec).role = JobRole::Script;
        let mut child = issued(2, 1, JobState::Running);
        Arc::make_mut(&mut child.spec).role = JobRole::Script;
        let roots = [parent, job(5, 1, "other")];
        let mut window = Window::opened(
            root(),
            ConversationPage {
                first: 0,
                records: Vec::new(),
                facts: Default::default(),
            },
            Vec::new(),
            vec![ChildPage {
                parent: roots[0].id,
                after: None,
                jobs: vec![child.clone(), issued(3, 1, JobState::Completed)],
                more: true,
            }],
        );
        transition(&mut child, JobState::Interrupted, 8_000);
        transition(&mut child, JobState::Running, 9_000);
        transition(&mut child, JobState::WaitingInput, 9_100);
        live.jobs.insert(child.id, child.clone());
        let rows = |window: &Window| Families::All(window).rows(&live, roots.iter());
        let first = rows(&window);
        assert!(matches!(&first[1], Line::Job { job, indent: 1 } if job.as_ref() == &child));
        assert!(
            matches!(&first[2], Line::More { parent, after: None, indent: 2 } if *parent == child.id)
        );
        let grandchild = issued(4, 2, JobState::Completed);
        window.read_calls(vec![ChildPage {
            parent: child.id,
            after: None,
            jobs: vec![grandchild.clone()],
            more: true,
        }]);
        let read = rows(&window);
        assert!(matches!(&read[2], Line::Job { job, indent: 2 } if job.as_ref() == &grandchild));
        assert!(
            matches!(&read[3], Line::More { parent, after: Some(after), .. } if *parent == child.id && *after == grandchild.id)
        );
        assert!(
            matches!(&read[5], Line::More { parent, after: Some(after), .. } if *parent == roots[0].id && after.get() == 3)
        );
        assert!(matches!(&read[6], Line::Job { job, indent: 0 } if job.as_ref() == &roots[1]));
    }
}
