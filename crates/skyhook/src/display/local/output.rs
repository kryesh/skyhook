//! Following a job's output, taken in this process.
use super::{Open, Viewer};
use crate::display::subscription;
use skyhook_display::{Closure, Inspected, Missed, Output, OutputPush, Refusal};
use std::sync::{Arc, Weak};
use tokio::sync::watch;

/// A job's output a viewer follows in this process: read again once the job writes
/// output or moves, however often it did meanwhile, as the whole or as the page of a
/// field that follows the last read, each read taking its turn of the one the session's
/// subscriptions make at a time. It holds no output, and nothing of the session.
pub struct OutputSubscription {
    open: Weak<Open>,
    /// What the next read selects: a page of a field moves on past each page read.
    output: Output,
    changed: watch::Receiver<u64>,
    /// Set once a change was told that no read has taken in yet.
    due: bool,
    /// Set once a paged field has no more to give: nothing more is read.
    done: bool,
    /// Why what the viewer viewed of its session closed, once it has, which ends it.
    ending: watch::Receiver<Option<Closure>>,
}

impl Viewer {
    /// Follow the job output `output` selects: what it reads now, and what changes of
    /// it from then on.
    pub async fn follow_output(
        &self,
        output: Output,
    ) -> Result<(Inspected, OutputSubscription), Refusal> {
        self.ended()?;
        let open = self.open();
        // Followed before the first read, so a change while it reads is read again.
        let changed = open.session.store().follow(output.job);
        let mut subscription = OutputSubscription {
            open: Arc::downgrade(open),
            output,
            changed,
            due: false,
            done: false,
            ending: open.ending.clone(),
        };
        let read = subscription.read(open).await?;
        subscription.moved_past(&read);
        Ok((read, subscription))
    }
}

impl Drop for OutputSubscription {
    fn drop(&mut self) {
        // What tells it goes first, so the last of its job's followers to go finds no
        // one left to tell.
        drop(std::mem::replace(&mut self.changed, watch::channel(0).1));
        if let Some(open) = self.open.upgrade() {
            open.session.store().unfollow(self.output.job);
        }
    }
}

impl OutputSubscription {
    /// What changed next, once something has. Cancelling it loses nothing: a change it
    /// was told of is read by the next call.
    pub async fn recv(&mut self) -> Result<OutputPush, Missed> {
        loop {
            if let Some(closure) = *self.ending.borrow() {
                return Err(Missed::Closed(closure));
            }
            if self.due && !self.done {
                let open = self
                    .open
                    .upgrade()
                    .ok_or_else(|| subscription::closed(&self.ending))?;
                let read = self.read(&open).await;
                // A read that fails waits for the next change, which may answer it, but
                // one of a job that has ended, or past what the session holds of its
                // field: nothing will. It is due until that is decided.
                let ended = match &read {
                    Ok(_) => false,
                    Err(Refusal::Unheld(_)) => true,
                    Err(_) => {
                        let snapshot = open.session.jobs().snapshot(self.output.job).await;
                        snapshot.is_ok_and(|job| job.state.is_terminal())
                    }
                };
                self.due = false;
                match read {
                    Ok(read) if self.output.field.is_none() => {
                        return Ok(OutputPush::Replaced(read));
                    }
                    Ok(read) if self.moved_past(&read) => return Ok(OutputPush::Followed(read)),
                    Ok(_) => {}
                    Err(refusal) if ended => {
                        self.done = true;
                        return Ok(OutputPush::Ended(refusal));
                    }
                    Err(_) => {}
                }
                continue;
            }
            let (ending, changed) = (&mut self.ending, &mut self.changed);
            tokio::select! {
                missed = subscription::ending(ending) => return Err(missed),
                told = changed.changed(), if !self.done => match told {
                    Ok(()) => self.due = true,
                    Err(_) => self.done = true,
                },
            }
        }
    }

    async fn read(&self, open: &Open) -> Result<Inspected, Refusal> {
        let _turn = open.followed.turn().await;
        super::super::ops::reads::inspected(&open.session, self.output.clone()).await
    }

    /// Select, for a paged field, what follows `read`'s page: where it says the field
    /// goes on, or nothing once the field ended with it. Whether the page held any of
    /// it, after which the field may already hold more than the page: it is read again
    /// without waiting.
    fn moved_past(&mut self, read: &Inspected) -> bool {
        if self.output.field.is_none() {
            return false;
        }
        let preview = read.view.presentation.as_ref();
        let preview = preview.and_then(|presentation| presentation.preview.as_ref());
        match preview.and_then(|preview| preview.continuation()) {
            Some(next) => {
                self.output.start = Some(next.start);
                self.output.unit = Some(next.unit);
                self.output.offset = next.offset;
                self.output.byte = read.next_byte;
            }
            None => self.done = true,
        }
        self.due = preview.is_some_and(|preview| !preview.is_empty());
        self.due
    }
}

#[cfg(test)]
mod tests {
    use crate::display::local::tests::{new, sessions};
    use crate::display::ops::prompts::tests::next;
    use crate::display::serve::tests::{joined, wired};
    use crate::display::{OutputSubscription, Viewer};
    use crate::tests::bounded;
    use serde_json::json;
    use skyhook_display::interaction::ApprovalMode;
    use skyhook_display::job::{JobView, OutputPreview};
    use skyhook_display::session::RuntimeEvent;
    use skyhook_display::{Output, OutputPush, SetApprovals, StartScript};

    /// The lines of the page `view` shows.
    fn lines(view: &JobView) -> Vec<String> {
        let preview = view
            .presentation
            .as_ref()
            .and_then(|shown| shown.preview.as_ref());
        match preview {
            Some(OutputPreview::Lines(page)) => page.lines().into_iter().map(Into::into).collect(),
            _ => Vec::new(),
        }
    }

    /// What `followed` pushes next.
    async fn pushed(followed: &mut OutputSubscription) -> (bool, JobView) {
        match bounded(followed.recv()).await.unwrap() {
            OutputPush::Replaced(read) => (false, read.view),
            OutputPush::Ended(refusal) => panic!("{refusal}"),
            OutputPush::Followed(read) => (true, read.view),
        }
    }

    /// A viewer following a running command's output, here or across a connection, is
    /// pushed the whole again as it writes, and one following a page of its stdout is
    /// pushed each line it writes after that page, in order, page after page; a hushed
    /// connection is pushed nothing more.
    #[tokio::test]
    async fn a_followed_commands_new_lines_arrive_in_order_after_its_first_page() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let local = new(&sessions).await;
        let wired = wired(&sessions).await;
        let across = joined(&wired.client, &local).await;
        let local = Viewer::Local(local);
        let mode = ApprovalMode::Allow;
        bounded(local.call(SetApprovals { mode })).await.unwrap();
        let mut updates = bounded(local.observe()).await.unwrap().updates;
        let gate = |name: &str| root.path().join(name).display().to_string();
        let command = format!(
            "printf 'one\\n'; while [ ! -e '{}' ]; do sleep 0.01; done; printf 'two\\nthree\\n'; \
             while [ ! -e '{}' ]; do sleep 0.01; done",
            gate("next"),
            gate("done")
        );
        let call = json!({"command": command, "bg": true});
        let source = format!("return await tool.exec({call});");
        bounded(local.call(StartScript { source })).await.unwrap();
        let exec = |event| match event {
            RuntimeEvent::Job(job) if job.spec.tool == "exec" => Some(job.id),
            _ => None,
        };
        let job = next(&mut updates, exec).await;
        let mut followed = Vec::new();
        for viewer in [&local, &across] {
            let whole = viewer.follow_output(Output::whole(job));
            let (read, mut whole) = bounded(whole).await.unwrap();
            let mut view = read.view;
            while !serde_json::to_string(&view).unwrap().contains("one") {
                let (paged, read) = pushed(&mut whole).await;
                assert!(!paged);
                view = read;
            }
            let stdout = Output {
                field: Some("/result/stdout".parse().unwrap()),
                start: Some(1),
                ..Output::whole(job)
            };
            let (first, stdout) = bounded(viewer.follow_output(stdout)).await.unwrap();
            assert_eq!(lines(&first.view), ["one"]);
            followed.push(stdout);
        }
        std::fs::write(gate("next"), "").unwrap();
        for mut stdout in followed {
            let mut read = Vec::new();
            while read.len() < 2 {
                let (paged, view) = pushed(&mut stdout).await;
                assert!(paged);
                read.extend(lines(&view));
            }
            assert_eq!(read, ["two", "three"]);
        }
        // A connection hushed, as cutting it does, is pushed nothing more of it.
        let whole = across.follow_output(Output::whole(job));
        let (_, mut whole) = bounded(whole).await.unwrap();
        wired.hushed.cancel();
        std::fs::write(gate("done"), "").unwrap();
        let hushed = bounded(whole.recv()).await.err();
        assert_eq!(hushed, Some(skyhook_display::Missed::Disconnected));
        bounded(local.call(skyhook_display::Shutdown))
            .await
            .unwrap();
    }

    /// A finished command's stdout that the session's root keeps whole in a file, past
    /// what the session holds of it, a viewer reads to its end there, page after page,
    /// told how many lines it has, and a follower is pushed every page of it. A
    /// follower's read held at the root holds the one read a session's subscriptions make
    /// at a time, as a diff's does, and holds back no person's own read.
    /// Once a link replaced the file, what is past what the session holds is no longer available: a
    /// read of it is refused so, and a follower is pushed the pages the session holds,
    /// then told so once, and nothing more.
    #[tokio::test]
    async fn a_viewer_reads_and_follows_a_field_its_root_keeps_to_its_end() {
        use crate::display::ops::files::tests::{repository, saved};
        use skyhook_base::bounded::Bounded;
        use skyhook_display::job::output::{LinePage, PageLimit, PageUnit};
        use skyhook_display::{Base, Diff, ReadFile};
        use std::sync::atomic::Ordering::SeqCst;
        let (root, spill) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        repository(root.path());
        let (sessions, connector, _kept) =
            crate::display::local::tests::spilling(root.path(), spill.path());
        let session = new(&sessions).await;
        let local = Viewer::Local(session.clone());
        let mode = ApprovalMode::Allow;
        bounded(local.call(SetApprovals { mode })).await.unwrap();
        // 44,445 lines of 100 bytes: more than the session holds of one field.
        let command = "head -c 4400000 /dev/zero | tr '\\0' x | fold -w 99";
        let source = format!(
            "await tool.exec({}); return null;",
            json!({"command": command})
        );
        let mut updates = bounded(local.observe()).await.unwrap().updates;
        let scripted = bounded(local.call(StartScript { source })).await.unwrap();
        let exec = |event| match event {
            RuntimeEvent::Job(job) if job.spec.tool == "exec" => Some(job.id),
            _ => None,
        };
        let job = next(&mut updates, exec).await;
        let ended = skyhook_display::Outcome { job: scripted.job };
        bounded(local.call(ended)).await.unwrap();
        let page = |view: &JobView| -> LinePage {
            let preview = view
                .presentation
                .as_ref()
                .and_then(|shown| shown.preview.clone());
            match preview {
                Some(OutputPreview::Lines(page)) => page,
                preview => panic!("no line page: {preview:?}"),
            }
        };
        let from = |(start, offset, byte)| Output {
            field: Some("/result/stdout".parse().unwrap()),
            start: Some(start),
            unit: Some(PageUnit::Lines),
            offset,
            byte,
            limit: Some(PageLimit::new::<1000>()),
            ..Output::whole(job)
        };
        let (mut at, mut lines) = ((41_000, None, None), 0);
        let last = loop {
            let read = bounded(local.call(from(at))).await.unwrap();
            let page = page(&read.view);
            assert_eq!(page.total_lines, Some(44_445));
            lines += page.lines().len() - usize::from(at.1.is_some());
            match page.next_start {
                Some(start) => at = (start, page.next_offset, read.next_byte),
                None => break page,
            }
        };
        let end = "x".repeat(44);
        assert_eq!(
            (41_000 + lines - 1, last.lines().last().copied()),
            (44_445, Some(end.as_str()))
        );
        let followed = local.follow_output(from((41_000, None, None)));
        let (first, mut followed) = bounded(followed).await.unwrap();
        let (mut held, mut page_ended) = (page(&first.view), false);
        let mut pages = 1;
        while held.next_start.is_some() {
            let OutputPush::Followed(read) = bounded(followed.recv()).await.unwrap() else {
                panic!("a page is followed");
            };
            (held, page_ended) = (page(&read.view), true);
            pages += 1;
        }
        assert!(page_ended && pages > 1);
        assert_eq!(held, last);

        let diff = Diff {
            base: Base::Head,
            extra: Default::default(),
        };
        let (_, mut files) = bounded(session.subscribe_files(diff)).await.unwrap();
        let entered = async || bounded(connector.serving.calls.entered.notified()).await;
        let open = session.open().clone();
        let one_read_out = || {
            use futures_util::FutureExt as _;
            open.followed.turn().now_or_never().is_none()
        };
        connector.serving.calls.holding.store(true, SeqCst);
        std::fs::write(root.path().join("a"), "a").unwrap();
        let (store, agent) = (session.session().store(), session.session().root_agent());
        bounded(store.append(agent.clone(), saved("/w/a")))
            .await
            .unwrap();
        let diffed = tokio::spawn(async move { files.recv().await.map(drop) });
        entered().await;
        assert!(one_read_out());
        connector.serving.calls.permits.add_permits(1);
        assert!(bounded(diffed).await.unwrap().is_ok());
        let (viewer, output) = (local.clone(), from(at));
        let followed = tokio::spawn(async move { viewer.follow_output(output).await.map(drop) });
        entered().await;
        assert!(one_read_out());
        let read = ReadFile {
            path: crate::tests::text(root.path().join("a")),
            from: skyhook_base::files::ReadFrom::Start,
            limit: Bounded::new::<10>(),
        };
        let viewer = local.clone();
        let asked = tokio::spawn(async move { viewer.call(read).await.map(|read| read.unwrap()) });
        entered().await;
        connector.serving.calls.holding.store(false, SeqCst);
        connector.serving.calls.permits.add_permits(2);
        let asked = bounded(asked).await.unwrap().unwrap();
        assert_eq!(asked.bytes.as_slice(), b"a");
        assert!(bounded(followed).await.unwrap().is_ok());

        let kept = std::fs::read_dir(spill.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let kept = std::fs::read_dir(kept.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, "y\n".repeat(30_000)).unwrap();
        std::fs::remove_file(kept.path()).unwrap();
        std::os::unix::fs::symlink(&outside, kept.path()).unwrap();
        let gone = "execute failed: saved output for /result/stdout is no longer available";
        let past = Err(skyhook_display::Refusal::Said(gone.into()));
        let read = local.call(from(at)).await.map(drop);
        assert_eq!(read, past);
        let followed = local.follow_output(from((41_000, None, None)));
        let (_, mut followed) = bounded(followed).await.unwrap();
        let ended = loop {
            match bounded(followed.recv()).await.unwrap() {
                OutputPush::Followed(read) => assert!(!page(&read.view).lines().is_empty()),
                OutputPush::Replaced(_) => panic!("a page is followed"),
                OutputPush::Ended(refusal) => break Err(refusal),
            }
        };
        assert_eq!(ended, past);
        bounded(local.call(skyhook_display::Shutdown))
            .await
            .unwrap();
        let closed = bounded(followed.recv()).await.map(drop);
        assert!(matches!(closed, Err(skyhook_display::Missed::Closed(_))));
    }
}
