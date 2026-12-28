//! The prompts a viewer queues for its session's root agent, and takes back.
use crate::display::local::Viewer;
use skyhook_display::{EditRow, Enqueue, Enqueued, FinishEdit, Queued, Withdraw};
use skyhook_display::{Perform, Refusal};

/// Each prompt admitted for what it names before anything of the session runs or is
/// journaled for them, then all queued: from here the root may take them.
impl Perform<Viewer> for Enqueue {
    async fn perform(self, on: &Viewer) -> Result<Enqueued, Refusal> {
        let session = on.session();
        let accepted = self.prompts.last().and_then(|last| {
            on.accepting(skyhook_display::Selection {
                choice: last.choice.clone()?,
                mode: last.mode.clone()?,
            })
        });
        let rows = session.enqueue(self.prompts, self.seen, accepted).await?;
        let revision = session.store().revision();
        Ok(Enqueued { rows, revision })
    }
}

impl Perform<Viewer> for Withdraw {
    async fn perform(self, on: &Viewer) -> Result<Option<Queued>, Refusal> {
        let withdrawn = on.session().withdraw(self.row).await;
        Ok(withdrawn.map(Queued::from))
    }
}

impl Perform<Viewer> for EditRow {
    async fn perform(self, on: &Viewer) -> Result<Queued, Refusal> {
        on.session().edit_row(self.row, on.editor()).await
    }
}

impl Perform<Viewer> for FinishEdit {
    async fn perform(self, on: &Viewer) -> Result<(), Refusal> {
        on.session()
            .finish_edit(self.row, on.editor(), self.end)
            .await
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::Updates;
    use crate::display::local::tests::{new, sessions};
    use crate::tests::bounded;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::agent::Seen;
    use skyhook_display::provider::model::ModelRef;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};
    use skyhook_display::{EditEnd, Update};
    use skyhook_media::Attachment;

    /// `text` to queue, on the root's own model and in its mode.
    fn queued(text: &str) -> Queued {
        Queued {
            text: text.to_owned(),
            attachments: Vec::new(),
            choice: None,
            mode: None,
        }
    }

    /// What `found` finds in the first record `updates` yields that it finds anything in.
    pub(in crate::display) async fn recorded<T>(
        updates: &mut Updates,
        found: impl Fn(&SessionEvent) -> Option<T>,
    ) -> T {
        bounded(async {
            loop {
                if let Update::Event(update) = updates.recv().await.unwrap()
                    && let RuntimeEvent::Record(record) = &update.event
                    && let Some(found) = found(&record.event)
                {
                    return found;
                }
            }
        })
        .await
    }

    /// Queue a prompt the root of `viewer`'s session refuses, as its model takes no
    /// images, and wait for the turn that refused it to fail: the session then holds
    /// the prompt with that turn.
    pub(in crate::display) async fn held(viewer: &Viewer) {
        let mut updates = viewer.observe().await.unwrap().updates;
        let image = Attachment::Image {
            file: None,
            image: crate::tests::png(b"").await,
        };
        let prompt = Queued {
            attachments: vec![image],
            ..queued("look")
        };
        let enqueue = viewer.call(Enqueue {
            prompts: vec![prompt],
            seen: Seen::At(0),
        });
        bounded(enqueue).await.unwrap();
        let failed = |event: &SessionEvent| matches!(event, SessionEvent::AgentFailed { .. });
        recorded(&mut updates, |event| failed(event).then_some(())).await;
    }

    /// What a viewer reads the root to hold.
    fn rows(viewer: &Viewer) -> Vec<skyhook_display::session::QueuedRow> {
        let snapshot = viewer.session().store().observe().snapshot;
        snapshot.activity[&viewer.facts().root].queued.clone()
    }

    /// What a session holds belongs to no viewer: a row one viewer queued is read by
    /// another, which can take it back once the first has gone, as it was queued.
    #[tokio::test]
    async fn a_held_row_is_read_and_taken_back_by_any_viewer() {
        let root = tempfile::tempdir().unwrap();
        let sessions = sessions(root.path());
        let first = new(&sessions).await;
        let session = first.facts().id;
        let opening = skyhook_display::Opening::resume(session, Attended);
        let second = bounded(sessions.open(opening)).await.unwrap();
        held(&first).await;
        let [row] = &rows(&second)[..] else {
            panic!("one row is held")
        };
        let id = row.id;
        let edit = || EditRow { row: id };
        let cancel = || FinishEdit {
            row: id,
            end: EditEnd::Cancel,
        };
        let mut original = bounded(first.call(edit())).await.unwrap();
        assert_eq!(
            rows(&second)[0].state,
            skyhook_display::session::QueueState::Editing
        );
        assert!(matches!(
            bounded(second.call(edit())).await,
            Err(Refusal::RowEditing)
        ));
        assert!(
            bounded(second.call(Withdraw { row: id }))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(bounded(second.call(cancel())).await, Err(Refusal::NoEdit));
        original.mode = Some("gone".parse().unwrap());
        let save = FinishEdit {
            row: id,
            end: EditEnd::Save(original),
        };
        assert!(matches!(
            bounded(first.call(save)).await,
            Err(Refusal::UnknownMode(_))
        ));
        bounded(first.clone().call(cancel())).await.unwrap();
        let again = bounded(first.call(edit())).await.unwrap();
        assert_eq!((again.text.as_str(), again.attachments.len()), ("look", 1));
        drop(first);
        // Departure releases the edit in order with the next viewer's call.
        let withdrawn = bounded(second.call(Withdraw { row: row.id }))
            .await
            .unwrap();
        assert_eq!(withdrawn.map(|queued| queued.text).as_deref(), Some("look"));
        assert!(rows(&second).is_empty());
        let again = bounded(second.call(Withdraw { row: row.id }))
            .await
            .unwrap();
        assert!(again.is_none());
        second.session().shutdown().await.unwrap();
    }

    /// A message leaves questions and approvals open, whether accepted or refused.
    #[tokio::test]
    async fn queueing_a_message_leaves_every_prompt_answerable() {
        use crate::display::ops::prompts::tests::{asked, command, unasked};
        use skyhook_display::Answer;
        use skyhook_display::agent::QuestionAnswer;
        use skyhook_display::interaction::{Dismissed, PromptAnswer};
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let mut shown = viewer.observe().await.unwrap().updates;
        let ask = || {
            let session = viewer.session().clone();
            let script = "return await tool.ask({header:'name',prompt:'Which name?'});";
            tokio::spawn(async move { session.run_script(script).await.unwrap().value })
        };
        let waiting = ask();
        let (first, _) = asked(&mut shown).await;
        let absent: ModelRef = "test/absent".parse().unwrap();
        let unknown = Queued {
            choice: Some(absent.clone().into()),
            ..queued("second")
        };
        let batch = |prompts| Enqueue {
            prompts,
            seen: Seen::At(0),
        };
        let refused = bounded(viewer.call(batch(vec![queued("first"), unknown]))).await;
        assert_eq!(refused.unwrap_err(), Refusal::UnknownModel(absent));
        assert!(rows(&viewer).is_empty());
        bounded(viewer.call(batch(vec![]))).await.unwrap();
        let pending = || viewer.session().store().observe().snapshot.views.prompts;
        assert!(pending().contains_key(&first));

        let ran = command(&viewer);
        let (approval, _) = asked(&mut shown).await;
        let later = ask();
        let (second, _) = asked(&mut shown).await;
        let send = batch(vec![queued("new prompt")]);
        bounded(viewer.call(send)).await.unwrap();
        let prompts = pending();
        for prompt in [first, approval, second] {
            assert!(prompts.contains_key(&prompt));
        }

        let reply = [("name".parse().unwrap(), QuestionAnswer::Text("Ada".into()))];
        let answer = Answer {
            prompt: first,
            answer: PromptAnswer::Questions(reply.into()),
        };
        bounded(viewer.call(answer)).await.unwrap();
        unasked(&mut shown, first).await;
        let result = bounded(waiting).await.unwrap();
        assert_eq!(result["value"]["result"], "Ada");
        let dismiss = |prompt| Answer {
            prompt,
            answer: PromptAnswer::Dismiss(Dismissed::Dropped),
        };
        assert_eq!(viewer.call(dismiss(first)).await, Err(Refusal::Answered));
        for prompt in [approval, second] {
            bounded(viewer.call(dismiss(prompt))).await.unwrap();
        }
        bounded(ran).await.unwrap();
        bounded(later).await.unwrap();
        viewer.session().shutdown().await.unwrap();
    }
}
