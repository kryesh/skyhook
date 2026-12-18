//! One agent's history, read by index: its projection, its completed requests, and the
//! entries a record references.

use super::{
    decode::*,
    encode::json,
    message::{Messages, Scope, committed},
    requests::reported_at,
    *,
};
use crate::session::{CompletedRequest, Projected, Projection};
use skyhook_display::identity::SessionId;
use skyhook_display::session::{
    EntryKind, Message, MessageRole, SessionEvent, requests::PhaseKind,
};

/// `agent`'s latest entry of `kind` at or before `through`.
pub(in crate::session) fn latest(
    db: &Db,
    agent: i64,
    kind: EntryKind,
    through: RecordSeq,
) -> DbResult<Option<RecordSeq>> {
    let found = db.query_row(
        "SELECT max(seq) FROM entry WHERE agent = ?1 AND kind = ?2 AND seq <= ?3",
        params![agent, kind, through],
        |row| Ok(row.get::<Option<i64>>(0)?.map(sequence)),
    )?;
    Ok(found.flatten())
}

/// `agent`'s history through `through`: `checkpoint` with its retained sources, then
/// the history fold of the agent's records after its frontier, from the request the
/// first response after it may answer.
pub(in crate::session) fn project(
    db: &Db,
    session: SessionId,
    agent: i64,
    checkpoint: Option<RecordSeq>,
    through: RecordSeq,
) -> DbResult<(Projection, bool)> {
    let mut images = false;
    let mut projection = Projection::default();
    let mut frontier = RecordSeq::default();
    if let Some(entry) = checkpoint {
        let (at, summary, retained) =
            compaction(db, entry)?.ok_or_else(|| corrupt("checkpoint is not a compaction"))?;
        frontier = at;
        let summary = Messages::load(db, Scope::Only(&[summary]))?.take(summary)?;
        images = Projection::has_images(&summary);
        projection.checkpoint = Some(entry);
        projection.messages.push(Projected::unbound(entry, summary));
        let mut sources = committed(db, &retained)?;
        for source in retained {
            let message = (sources.remove(&source))
                .ok_or_else(|| corrupt("retained source is not a committed message"))?;
            images |= Projection::has_images(&message);
            (projection.messages).push(Projected::unbound(source.into(), message));
        }
    }
    let kinds: Vec<_> = (EntryKind::ALL.into_iter())
        .filter(|kind| kind.history_folded())
        .collect();
    let mut entries = db.query(
        "SELECT seq FROM entry WHERE agent = ?1 AND seq > ?2 AND seq <= ?3 \
         AND kind IN (SELECT value FROM json_each(?4))",
        params![agent, frontier, through, json(&kinds)?],
        entry,
    )?;
    entries.extend(latest(db, agent, EntryKind::ModelRequested, frontier)?);
    entries.sort_unstable();
    let mut requested = None;
    for record in decode_records(db, session, Scope::Only(&entries))? {
        if let SessionEvent::MessageCommitted { message } = &record.event {
            images |= Projection::has_images(message);
        }
        projection.apply(&mut requested, &record);
    }
    Ok((projection, images))
}

/// The checkpoint journaled at `entry`, if one was: its frontier, its summary's message
/// row and its retained sources, in order.
pub(in crate::session) fn compaction(
    db: &Db,
    entry: RecordSeq,
) -> DbResult<Option<(RecordSeq, i64, Vec<MessageSeq>)>> {
    let Some((frontier, summary)) = db.query_row(
        "SELECT frontier, message FROM compaction WHERE entry = ?1",
        params![entry],
        |row| Ok((sequence(row.get(0)?), row.get::<i64>(1)?)),
    )?
    else {
        return Ok(None);
    };
    let retained = db.query(
        "SELECT source FROM compaction_retained WHERE compaction = ?1 ORDER BY source",
        params![entry],
        |row| Ok(sequence(row.get(0)?).message()),
    )?;
    Ok(Some((frontier, summary, retained)))
}

/// `agent`'s requests after `after` that completed by `through`, in order.
pub(in crate::session) fn completed_requests(
    db: &Db,
    agent: i64,
    after: RecordSeq,
    through: RecordSeq,
) -> DbResult<Vec<CompletedRequest>> {
    db.query(
        "SELECT r.context, r.history_through, s.reported, s.reported_input_tokens, \
           s.reported_cached_input_tokens, s.reported_cache_write_input_tokens, \
           s.reported_output_tokens \
         FROM entry e JOIN model_request r ON r.entry = e.seq \
         JOIN request_state s ON s.request = e.seq \
         WHERE e.agent = ?1 AND e.kind = ?2 AND e.seq > ?3 AND s.phase = ?4 AND s.phased <= ?5 \
         ORDER BY e.seq",
        params![
            agent,
            EntryKind::ModelRequested,
            after,
            PhaseKind::Completed,
            through
        ],
        |row| {
            Ok(CompletedRequest {
                context: sequence(row.get(0)?),
                through: message_at(row, 1)?,
                usage: reported_at(row, 2)?,
            })
        },
    )
}

/// Each origin and its consecutive tool results, in order through `through`. None
/// unless every origin is a non-state commit of `agent`.
pub(in crate::session) fn exchanges(
    db: &Db,
    agent: i64,
    origins: &[MessageSeq],
    through: RecordSeq,
) -> DbResult<Option<Vec<(MessageSeq, Message)>>> {
    use std::{collections::HashMap, ops::ControlFlow};

    // Seek once per exchange and stop at the next non-tool commit. Left joins
    // keep a missing result row from silently shortening the exchange.
    let mut members = Vec::new();
    let mut ids = Vec::new();
    for &origin in origins {
        let first = members.len();
        db.scan(
            "SELECT e.seq, c.message, m.role, m.role != ?5 FROM entry e \
             LEFT JOIN message_commit c ON c.entry = e.seq LEFT JOIN message m ON m.id = c.message \
             WHERE e.agent = ?1 AND e.kind = ?2 AND e.seq >= ?3 AND e.seq <= ?4 ORDER BY e.seq",
            params![
                agent,
                EntryKind::MessageCommitted,
                origin,
                through,
                MessageRole::Tool
            ],
            |row| -> DbResult<_> {
                let member = entry(row)?.message();
                if members.len() == first {
                    if member != origin
                        || optional_enum_column::<MessageRole>(row, 2)?
                            .is_none_or(|role| role == MessageRole::State)
                    {
                        return Ok(ControlFlow::Break(()));
                    }
                } else if row.get::<Option<bool>>(3)? == Some(true) {
                    return Ok(ControlFlow::Break(()));
                }
                let id = row
                    .get::<Option<i64>>(1)?
                    .ok_or_else(|| corrupt("an exchange member is not a committed message"))?;
                members.push(member);
                ids.push(id);
                Ok(ControlFlow::Continue(()))
            },
        )?;
        if members.len() == first {
            return Ok(None);
        }
    }
    // Exchanges can overlap. Move each distinct payload out of the batch,
    // copying only if another exchange needs that same message.
    let mut messages = Messages::load(db, Scope::Only(&ids))?;
    let mut positions = HashMap::new();
    let mut exchanges: Vec<(MessageSeq, Message)> = Vec::with_capacity(ids.len());
    for (member, id) in members.into_iter().zip(ids) {
        let message = match positions.insert(id, exchanges.len()) {
            Some(index) => exchanges[index].1.clone(),
            None => messages.take(id)?,
        };
        exchanges.push((member, message));
    }
    Ok(Some(exchanges))
}

/// The latest agent request of the agent the SQL `agent` names, within `bound`, or 0;
/// `?2` and `?3` bind the model_requested kind and the agent purpose.
pub(super) fn since_agent_request(agent: &str, bound: &str) -> String {
    format!(
        "coalesce((SELECT q.seq FROM entry q JOIN model_request r ON r.entry = q.seq \
           JOIN model_context x ON x.entry = r.context \
           WHERE q.agent = {agent} AND q.kind = ?2 AND x.purpose = ?3 {bound} \
           ORDER BY q.seq DESC LIMIT 1), 0)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        db::tests::{Fixture, call, result, user},
        tests::committed,
    };

    #[test]
    fn retained_exchanges_follow_their_origins_and_stop_at_the_frontier() {
        let mut fixture = Fixture::new();
        let root = fixture.start("/w");
        let agent = agent_row(&fixture.db, &root).unwrap().unwrap();
        let prompt = fixture.one(root.clone(), committed(user("prompt")));
        let assistant = Message::Assistant(vec![call("a", "read")]);
        let origin = fixture.one(root.clone(), committed(assistant));
        let result = fixture.one(root.clone(), result("a", "read", Vec::new()));
        let end = fixture.one(root, committed(user("later")));
        let read = |origins: &[RecordSeq], through| {
            let origins: Vec<_> = origins.iter().map(|seq| seq.message()).collect();
            exchanges(&fixture.db, agent, &origins, through)
                .unwrap()
                .map(|rows| {
                    rows.into_iter()
                        .map(|(seq, _)| RecordSeq::from(seq))
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(
            read(&[origin, prompt, origin], end).unwrap(),
            [origin, result, prompt, origin, result]
        );
        assert_eq!(read(&[origin], origin).unwrap(), [origin]);
        assert_eq!(read(&[prompt, end], result), None);
    }
}
