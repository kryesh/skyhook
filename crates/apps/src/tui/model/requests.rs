//! Metadata-only request rows and request timing.

use super::Entry;

use crate::tui::format::{Timing, clean};
use chrono::{Local, NaiveDate};
use skyhook_display::provider::protocol::Usage;
use skyhook_display::session::{
    ModelPurpose, RequestNumber, RequestRecord, RequestSeq, RequestStatus,
};
use skyhook_display::words::count;
use skyhook_display::words::{Precision, local_time};

#[derive(Clone, PartialEq, Eq)]
pub struct RequestRow {
    pub sequence: RequestSeq,
    pub number: RequestNumber,
    pub purpose: ModelPurpose,
    pub model: String,
    pub status: RequestStatus,
    pub usage: Usage,
    /// When the request was sent, on the local clock.
    pub sent: String,
    pub timing: Timing,
}

impl RequestRow {
    pub fn metadata(&self) -> [String; 5] {
        [
            self.number.to_string(),
            self.sent.clone(),
            self.purpose.word().into(),
            self.model.clone(),
            self.status.label(),
        ]
    }

    pub fn statistics(&self) -> [String; 4] {
        let tokens = |tokens: Option<u64>| tokens.map_or_else(|| "—".into(), count);
        [
            tokens(self.usage.output_tokens),
            tokens(self.usage.input_tokens),
            tokens(self.usage.cached_input_tokens),
            self.timing.took().unwrap_or_default(),
        ]
    }
}

pub(super) fn request_entry(
    sequence: RequestSeq,
    record: &RequestRecord,
    today: NaiveDate,
) -> Entry {
    Entry::request_entry(RequestRow {
        sequence,
        number: record.number,
        purpose: record.purpose,
        model: clean(record.profile.profile.model.as_str()).replace('\n', " "),
        status: record.phase.status(),
        usage: record.usage,
        sent: local_time(record.requested_millis, today, &Local, Precision::Seconds),
        timing: request_timing(record),
    })
}

/// From the request until it settled, counting while it may still produce an outcome.
pub(super) fn request_timing(record: &RequestRecord) -> Timing {
    let start = record.requested_millis;
    match record.phase.settled_at() {
        Some(until) => Timing::Took {
            since: start,
            until,
        },
        None => Timing::Since(start),
    }
}
