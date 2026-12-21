//! A model request as the requests table shows it: where it stands, what it read and wrote,
//! and, opened, each run of attempts that failed alike and what it was sent on.
use skyhook_display::session::RequestRecord;
use skyhook_display::words;

/// The share of its model's context a completed request filled.
pub fn context(request: &RequestRecord) -> Option<u64> {
    let tokens = request.phase.completed_usage()?.occupancy()?;
    words::percent(tokens, request.profile.profile.max_context.get())
}

/// Whether a request's share of its model's context nears compaction.
pub fn crowded(share: u64) -> bool {
    share >= 70
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::tests::request;
    use skyhook_display::session::RequestPhase;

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
