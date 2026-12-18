//! A model request as the requests table shows it: where it stands, what it read and wrote,
//! and, opened, each run of attempts that failed alike and what it was sent on.
use skyhook_display::RequestAt;
use skyhook_display::session::{ModelPurpose, RequestPhase, RequestRecord, RequestRow};
use skyhook_display::words;

use super::Keyed;

impl Keyed for RequestRow {
    type Key = u64;
    type Cursor = RequestAt;

    fn key(&self) -> u64 {
        self.1.number.0.get()
    }
}

/// Where a request stands, as its row's mark says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Pending,
    Receiving,
    Retrying,
    Failed,
    Interrupted,
    Completed,
}

/// Where `request` stands and what its row says of it.
pub fn standing(request: &RequestRecord) -> (Standing, String) {
    match &request.phase {
        RequestPhase::Requested => (Standing::Pending, "Pending".to_owned()),
        RequestPhase::Open { .. } => (Standing::Receiving, "Receiving".to_owned()),
        RequestPhase::Retrying { attempt, .. } => {
            (Standing::Retrying, words::retrying(attempt + 1))
        }
        RequestPhase::Failed { .. } => (Standing::Failed, "Failed".to_owned()),
        RequestPhase::Interrupted { .. } => (Standing::Interrupted, "Interrupted".to_owned()),
        RequestPhase::Completed { .. } => (Standing::Completed, "Completed".to_owned()),
    }
}

/// What a request was for.
pub fn purpose(request: &RequestRecord) -> &'static str {
    match request.purpose {
        ModelPurpose::Agent => "Turn",
        ModelPurpose::Compaction => "Compaction",
    }
}

/// The share of its model's context a completed request filled.
pub fn context(request: &RequestRecord) -> Option<u64> {
    let tokens = request.phase.completed_usage()?.occupancy()?;
    words::percent(tokens, request.profile.profile.max_context.get())
}

/// Whether a request's share of its model's context nears compaction.
pub fn crowded(share: u64) -> bool {
    share >= 70
}

/// Whether a request took more than one attempt, which its count marks.
pub fn retried(request: &RequestRecord) -> bool {
    request.attempts > 1
}

/// One line of an opened request's attempts: which attempts, then what came of them, then
/// how long each waited before the next, as `attempts 1–2`, `Overloaded`, `retried after
/// 4s, then 9s`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempts {
    pub which: String,
    pub came: String,
    pub waited: Option<String>,
}

/// The lines of `request`'s attempts: a line per run of attempts that failed alike, and its
/// last attempt where it failed.
pub fn attempts(request: &RequestRecord) -> Vec<Attempts> {
    let retried = request.retried.iter().map(|run| {
        let delays: Vec<_> = (run.delays.iter())
            .map(|delay| words::duration(delay.millis() as i64))
            .collect();
        Attempts {
            which: words::attempts(run.first, run.last),
            came: run.failure.to_string(),
            waited: (!delays.is_empty())
                .then(|| format!("retried after {}", delays.join(", then "))),
        }
    });
    let failed = match &request.phase {
        RequestPhase::Failed {
            attempt: Some(attempt),
            failure,
            ..
        } => Some(Attempts {
            which: words::attempts(*attempt, *attempt),
            came: failure.to_string(),
            waited: None,
        }),
        _ => None,
    };
    retried.chain(failed).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::tests::request;
    use skyhook_display::provider::ProviderErrorKind;
    use skyhook_display::session::{Failure, FailureRun, RequestFailure};
    use std::time::Duration;

    /// Each run of attempts that failed alike is one line with the delays it waited, in
    /// order, and a failed request's last attempt is a line of its own.
    #[test]
    fn a_request_says_each_run_of_its_retries() {
        let mut retried = request(RequestPhase::Completed {
            attempt: 3,
            at: 9_000,
            usage: None,
            reply: None,
        });
        retried.attempts = 3;
        retried.retried = vec![FailureRun {
            failure: ProviderErrorKind::Unavailable.error("over capacity"),
            first: 1,
            last: 2,
            delays: vec![Duration::from_secs(4).into(), Duration::from_secs(9).into()],
        }];
        let lines = attempts(&retried);
        let said: Vec<_> = (lines.iter())
            .map(|line| (line.which.as_str(), line.waited.as_deref()))
            .collect();
        assert_eq!(
            said,
            [("attempts 1–2", Some("retried after 4.0s, then 9.0s"))]
        );
        let failure = Failure::Provider("over capacity".to_owned(), ProviderErrorKind::Unavailable);
        let failed = request(RequestPhase::Failed {
            attempt: Some(1),
            failure: RequestFailure::Model(failure),
            at: 2_500,
        });
        let lines = attempts(&failed);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].which, "attempt 1");
        assert!(super::retried(&retried_request()) && !super::retried(&failed));
    }

    fn retried_request() -> RequestRecord {
        let mut request = request(RequestPhase::Requested);
        request.attempts = 2;
        request
    }

    /// A completed request fills the share of its model's context its reported usage
    /// takes, rounded, crowded from seventy percent; one still open fills none yet.
    #[test]
    fn a_completed_request_fills_its_share_of_the_context() {
        let usage = |input, output| skyhook_display::provider::protocol::Usage {
            input_tokens: Some(input),
            cached_input_tokens: Some(0),
            cache_write_input_tokens: None,
            output_tokens: Some(output),
        };
        let completed = |input, output| {
            request(RequestPhase::Completed {
                attempt: 1,
                at: 3_000,
                usage: Some(usage(input, output)),
                reply: None,
            })
        };
        assert_eq!(context(&completed(63_000, 1_000)), Some(50));
        assert_eq!(context(&completed(89_000, 600)), Some(70));
        assert!(crowded(70) && !crowded(69));
        assert_eq!(context(&request(RequestPhase::Requested)), None);
    }
}
