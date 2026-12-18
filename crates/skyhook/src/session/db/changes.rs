//! File changes: the files a job, the host or a viewer wrote or removed on a target, and
//! those a job may change, journaled as it launches.

use super::{decode::*, encode::*, message::Scope, pages::*, *};
use crate::session::agent_state::{Saves, Untold};
use skyhook_base::path::TargetPath;
use skyhook_config::target::TargetRef;
use skyhook_display::Edit;
use skyhook_display::identity::SessionId;
use skyhook_display::session::{
    ChangeAuthor, ChangeAuthorKind, EventRecord, FileChange, Page, RecordSeq, SessionEvent,
};
use std::collections::HashMap;

impl Encoder {
    pub(super) fn changes(&mut self, db: &Db, entry: Entry, event: &SessionEvent) -> DbResult<()> {
        match event {
            SessionEvent::FilesChanged {
                by: ChangeAuthor::Job(job),
                ..
            } => {
                // Read before this commit's fold writes the job's status, it names the
                // record that stands as the job finishes, whose files the change is.
                let files = db.query_row(
                    "SELECT changing FROM job_status WHERE job = ?1",
                    params![job.get()],
                    |row| Ok(row.get::<Option<i64>>(0)?),
                )?;
                let files = files.flatten().ok_or_else(|| {
                    rejected("a job's change names nothing its launch journaled it may change")
                })?;
                db.execute(
                    "INSERT INTO file_change (entry, author, files) VALUES (?1, 'job', ?2)",
                    params![entry.seq, files],
                )
                .map(drop)
            }
            SessionEvent::FilesChanged {
                by,
                target,
                changes,
            } => {
                self.file_set(db, entry, target, changes)?;
                db.execute(
                    "INSERT INTO file_change (entry, author, files) VALUES (?1, ?2, ?1)",
                    params![entry.seq, by.kind()],
                )
                .map(drop)
            }
            SessionEvent::JobChanging {
                job,
                target,
                changes,
            } => {
                self.file_set(db, entry, target, changes)?;
                db.execute(
                    "INSERT INTO job_changing (entry, job) VALUES (?1, ?2)",
                    params![entry.seq, job.get()],
                )
                .map(drop)
            }
            _ => unreachable!("{} is not a file change", event.kind()),
        }
    }

    /// The files `entry` names on `target`.
    fn file_set(
        &mut self,
        db: &Db,
        entry: Entry,
        target: &TargetRef,
        changes: &[FileChange],
    ) -> DbResult<()> {
        let target = self.target(db, target)?;
        db.execute(
            "INSERT INTO file_set (entry, target) VALUES (?1, ?2)",
            params![entry.seq, target],
        )?;
        for (position, change) in changes.iter().enumerate() {
            db.execute(
                "INSERT INTO file_set_path (entry, position, kind, path) VALUES (?1, ?2, ?3, ?4)",
                params![entry.seq, position, change.kind, change.path.as_str()],
            )?;
        }
        Ok(())
    }
}

/// Each path of the rows `sql` reads, by the record whose entry they belong to, in order.
fn paths(
    events: &Events,
    sql: &'static str,
    column: &'static str,
) -> DbResult<HashMap<i64, Vec<FileChange>>> {
    grouped(events.db, events.scoped(sql, column), |row| {
        Ok(FileChange {
            kind: enum_column(row, 1)?,
            path: row.get::<String>(2)?.into(),
        })
    })
}

pub(super) fn events(events: &mut Events) -> DbResult<()> {
    // The schema's CHECK ties the author to whether its files are its own, and its foreign
    // keys every path to the files it names.
    let mut changing = paths(
        events,
        "SELECT j.entry, p.kind, p.path FROM job_changing j \
         CROSS JOIN file_set_path p ON p.entry = j.entry {scope} ORDER BY j.entry, p.position",
        "j.entry",
    )?;
    let mut changed = paths(
        events,
        "SELECT c.entry, p.kind, p.path FROM file_change c \
         CROSS JOIN file_set_path p ON p.entry = c.files {scope} ORDER BY c.entry, p.position",
        "c.entry",
    )?;
    events.load(
        "SELECT j.entry, j.job, t.name FROM job_changing j \
         JOIN file_set s ON s.entry = j.entry JOIN target t ON t.id = s.target {scope}",
        "j.entry",
        |row| {
            Ok(SessionEvent::JobChanging {
                job: job(row.get(1)?)?,
                target: parsed(row.get(2)?)?,
                changes: take(&mut changing, row.get(0)?),
            })
        },
    )?;
    events.load(
        "SELECT c.entry, c.author, j.job, t.name FROM file_change c \
         JOIN file_set s ON s.entry = c.files LEFT JOIN job_changing j ON j.entry = c.files \
         JOIN target t ON t.id = s.target {scope}",
        "c.entry",
        |row| {
            let by = match enum_column(row, 1)? {
                ChangeAuthorKind::Job => ChangeAuthor::Job(job(row.get(2)?)?),
                ChangeAuthorKind::Host => ChangeAuthor::Host,
                ChangeAuthorKind::Viewer => ChangeAuthor::Viewer,
            };
            Ok(SessionEvent::FilesChanged {
                by,
                target: parsed(row.get(3)?)?,
                changes: take(&mut changed, row.get(0)?),
            })
        },
    )
}

/// Up to `limit` of the session's changes of files at `page`, by when each was journaled.
pub(in crate::session) fn edits(
    db: &Db,
    session: SessionId,
    page: Page<RecordSeq>,
    limit: usize,
) -> DbResult<Vec<Edit>> {
    let sql = paged_sql!("SELECT entry FROM file_change", "1", "entry", "?1");
    let seqs = paged(db, page, sql, Vec::new(), limit, entry)?;
    let records = decode_records(db, session, Scope::Only(&seqs))?;
    let edit = |record: &EventRecord| match &record.event {
        SessionEvent::FilesChanged {
            by,
            target,
            changes,
        } => Ok(Edit {
            at: record.sequence,
            timestamp_millis: record.timestamp_millis,
            agent: record.agent.clone(),
            by: *by,
            target: target.clone(),
            changes: changes.clone(),
        }),
        _ => Err(corrupt("a file change's entry is of another kind")),
    };
    records.iter().map(|record| edit(record)).collect()
}

/// Each path the session's journal records changed on its root, once, in order.
pub(in crate::session) fn root_changes(db: &Db) -> DbResult<Vec<TargetPath>> {
    db.query(
        "SELECT DISTINCT p.path FROM file_set_path p JOIN file_change c ON c.files = p.entry \
         JOIN file_set s ON s.entry = p.entry JOIN target t ON t.id = s.target \
         WHERE t.name = ?1 ORDER BY p.path",
        params![&TargetRef::Root],
        |row| Ok(TargetPath::new(row.get::<String>(0)?)),
    )
}

/// The term naming a person's saves, which their partial index (`file_change_saves`) is
/// used for only when it is written out, never bound.
macro_rules! saves {
    () => {
        "author = 'viewer'"
    };
}

/// Each path a person saved in `untold`, once, in order.
pub(in crate::session) fn saved(db: &Db, untold: Untold) -> DbResult<Vec<TargetPath>> {
    let Untold { after, through } = untold;
    db.query(
        // The saves first, by their own index, so the read costs what they hold.
        concat!(
            "SELECT DISTINCT p.path FROM file_change c INDEXED BY file_change_saves \
             CROSS JOIN file_set_path p ON p.entry = c.files \
             WHERE c.",
            saves!(),
            " AND c.entry > ?1 AND c.entry <= ?2 ORDER BY p.path"
        ),
        params![after.map_or(0, RecordSeq::get), through],
        |row| Ok(TargetPath::new(row.get::<String>(0)?)),
    )
}

/// Where the journal leaves a person's saves: the latest, and the latest message that told
/// the root agent of them.
pub(in crate::session) fn saves(db: &Db) -> DbResult<Saves> {
    let latest = db.query_row(
        concat!("SELECT max(entry) FROM file_change WHERE ", saves!()),
        Vec::new(),
        |row| Ok(row.get::<Option<i64>>(0)?.map(sequence)),
    )?;
    // Parts are numbered as their messages commit, and none is removed: the highest part
    // of an edited event is the latest message's.
    let told = db.query_row(
        "SELECT c.entry FROM user_part p JOIN message_commit c ON c.message = p.message \
         WHERE p.id = (SELECT max(part) FROM user_part_job_event WHERE kind = 'edited')",
        Vec::new(),
        |row| Ok(sequence(row.get(0)?)),
    )?;
    Ok(Saves {
        latest: latest.flatten(),
        told,
    })
}
