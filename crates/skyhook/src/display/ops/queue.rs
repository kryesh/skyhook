//! The prompts a viewer queues for its session's root agent, and takes back.
use crate::agent::QueuedPrompt;
use crate::display::local::Viewer;
use skyhook_display::{Enqueue, Enqueued, Queued, Withdraw};
use skyhook_display::{Perform, Refusal};

impl Perform<Viewer> for Enqueue {
    async fn perform(self, on: &Viewer) -> Result<Enqueued, Refusal> {
        let session = on.session();
        let mut prompts = Vec::with_capacity(self.prompts.len());
        for queued in self.prompts {
            let options = session.selection(queued.model.as_ref(), queued.mode.as_ref())?;
            let (text, attachments) = (queued.text, queued.attachments);
            prompts.push(QueuedPrompt {
                text,
                attachments,
                options,
            });
        }
        let rows = session.enqueue_prompts(prompts, self.seen).await?;
        let revision = session.store().revision();
        Ok(Enqueued { rows, revision })
    }
}

impl Perform<Viewer> for Withdraw {
    async fn perform(self, on: &Viewer) -> Result<Option<Queued>, Refusal> {
        let withdrawn = on.session().withdraw(self.row).await;
        Ok(withdrawn.map(|input| Queued {
            text: input.text(),
            model: input.model(),
            mode: input.mode(),
            attachments: input.attachments,
        }))
    }
}

#[cfg(test)]
pub(in crate::display) mod tests {
    use super::*;
    use crate::display::Updates;
    use crate::display::local::tests::{new, sessions};
    use crate::tests::bounded;
    use skyhook_display::Attendance::Attended;
    use skyhook_display::Update;
    use skyhook_display::agent::Seen;
    use skyhook_display::provider::model::ModelRef;
    use skyhook_display::session::{RuntimeEvent, SessionEvent};
    use skyhook_media::Attachment;

    /// `text` to queue, on the root's own model and in its mode.
    fn queued(text: &str) -> Queued {
        Queued {
            text: text.to_owned(),
            attachments: Vec::new(),
            model: None,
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
        drop(first);
        let [row] = &rows(&second)[..] else {
            panic!("one row is held")
        };
        assert_eq!((row.text.as_str(), row.attachments), ("look", 1));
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

    /// A batch with a prompt on a model the session does not have is refused whole,
    /// as a front end tells apart, and queues none of its prompts.
    #[tokio::test]
    async fn a_batch_naming_an_unknown_model_queues_none_of_its_prompts() {
        let root = tempfile::tempdir().unwrap();
        let viewer = new(&sessions(root.path())).await;
        let absent: ModelRef = "test/absent".parse().unwrap();
        let unknown = Queued {
            model: Some(absent.clone()),
            ..queued("second")
        };
        let prompts = vec![queued("first"), unknown];
        let seen = Seen::At(0);
        let refused = bounded(viewer.call(Enqueue { prompts, seen })).await;
        assert_eq!(refused.unwrap_err(), Refusal::UnknownModel(absent));
        assert!(rows(&viewer).is_empty());
        viewer.session().shutdown().await.unwrap();
    }
}
