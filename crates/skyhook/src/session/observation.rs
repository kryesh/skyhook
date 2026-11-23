//! Host-only observation: the live part of a session and the updates after it, which
//! share an atomic revision boundary, and what a viewer holds of what streams.
use skyhook_display::identity::AgentId;
use skyhook_display::provider::protocol::LiveResponse;
use skyhook_display::session::{
    ObservationSnapshot, ObservedEvent, ObservedResponse, RequestSeq, Views,
};
use skyhook_display::{Change, Growth, Piece};
use std::collections::HashMap;
use tokio::sync::broadcast;

pub struct Observation {
    pub snapshot: ObservationSnapshot,
    pub updates: broadcast::Receiver<ObservedEvent>,
}

/// What a viewer holds of each response that was streaming when it was last sent it.
pub(crate) type Sent = HashMap<(AgentId, RequestSeq), Held>;

/// How often each agent's responses were replaced, by a new attempt or by a journal
/// failure: a copy of a response replaced since it was sent is not the one it grew from.
pub(crate) type Replacements = HashMap<AgentId, u64>;

/// What a viewer holds of one streaming response.
pub(crate) struct Held {
    /// Its agent's replacements when it was sent.
    replaced: u64,
    lengths: Vec<usize>,
    current: Option<usize>,
}

/// What a viewer sent `views` whole holds of each response streaming in them.
pub(crate) fn seeded(views: &Views, replaced: &Replacements) -> Sent {
    let streaming = views.responses.iter().filter_map(|(key, response)| {
        let ObservedResponse::Streaming(live) = response else {
            return None;
        };
        let replaced = replaced.get(&key.0).copied().unwrap_or_default();
        Some((key.clone(), Held::of(replaced, live)))
    });
    streaming.collect()
}

/// What a viewer that holds `sent` of the responses in `views` is sent of `request`'s,
/// with `sent` brought up to what it then holds: nothing once the response is gone,
/// which updates of their own tell, or while the viewer holds all it would read.
pub(crate) fn since(
    views: &Views,
    replaced: &Replacements,
    request: &(AgentId, RequestSeq),
    sent: &mut Sent,
) -> Option<Change> {
    let Some(response) = views.responses.get(request) else {
        sent.remove(request);
        return None;
    };
    let ObservedResponse::Streaming(live) = response else {
        sent.remove(request);
        return Some(Change::Whole(response.clone()));
    };
    let replaced = replaced.get(&request.0).copied().unwrap_or_default();
    let held = sent
        .get_mut(request)
        .filter(|held| held.replaced == replaced);
    if let Some(grew) = held.and_then(|held| held.grow(live)) {
        return grew.map(Change::Grew);
    }
    sent.insert(request.clone(), Held::of(replaced, live));
    Some(Change::Whole(response.clone()))
}

impl Held {
    fn of(replaced: u64, live: &LiveResponse) -> Self {
        Self {
            replaced,
            lengths: live.blocks().iter().map(|block| block.text.len()).collect(),
            current: live.current_index(),
        }
    }

    /// What streamed into `live` since, which it brings this up to: none inside when
    /// nothing a viewer reads changed, as a usage report changes nothing, and none at
    /// all when `live` does not extend this copy.
    fn grow(&mut self, live: &LiveResponse) -> Option<Option<Growth>> {
        let blocks = live.blocks();
        let mut pieces = Vec::new();
        for (index, block) in blocks.iter().enumerate() {
            pieces.push(match self.lengths.get(index) {
                // The replacement count catches every copy this does not extend; a
                // fault past it is sent whole, never sliced.
                Some(&at) => match block.text.get(at..)? {
                    "" => continue,
                    text => Piece::Appended {
                        block: index,
                        at,
                        text: text.to_owned(),
                    },
                },
                None => Piece::Began {
                    block: index,
                    live: block.clone(),
                },
            });
        }
        let (held, current) = (self.lengths.iter().sum(), live.current_index());
        let grew = !pieces.is_empty() || current != self.current;
        *self = Self::of(self.replaced, live);
        let growth = |current| Growth {
            held,
            pieces,
            current,
        };
        Some(current.filter(|_| grew).map(growth))
    }
}
