//! One terminal follows its account remotely or owns its standalone store.
mod local;
pub use local::Local;

use skyhook::display::{Sessions, local::Sessions as Own};
use skyhook_display::identity::HostName;
use skyhook_display::{Preferences, PreferencesFor, RecentPush, Selection, SetSidebar, Sidebar};
use std::{path::Path, sync::Arc};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::task::AbortOnDropHandle;

pub struct Prefs {
    pub saved: watch::Sender<Preferences>,
    send: Arc<dyn Fn(Edit) + Send + Sync>,
    following: Option<AbortOnDropHandle<()>>,
}

enum Edit {
    Sidebar(bool),
    Flush(oneshot::Sender<()>),
}

impl Prefs {
    fn new(send: impl Fn(Edit) + Send + Sync + 'static) -> Self {
        Self {
            saved: watch::channel(Preferences::default()).0,
            send: Arc::new(send),
            following: None,
        }
    }

    /// A connected terminal uses only its account's preferences, even on a failed read.
    pub async fn load(
        sessions: &Sessions,
        workspace: &Path,
        product: &HostName,
        rooting: &crate::tether::Rooting,
        failed: impl Fn(String) + Send + 'static,
    ) -> (Self, Option<String>) {
        let sessions = match sessions {
            Sessions::Local(own) => {
                let (workspace, product) = (workspace.to_owned(), product.clone());
                let own = own.clone();
                // Keep the session tree and terminal work channel out of Tokio's
                // recursive Send proofs for both the loader and the writer.
                let failed: Box<dyn Fn(String) + Send> = Box::new(failed);
                let load: Box<dyn FnOnce() -> _ + Send> =
                    Box::new(move || Self::local(&own, Local::open(&workspace, &product), failed));
                return skyhook_base::blocking(load).await;
            }
            Sessions::Remote(sessions) => sessions,
        };
        let request = PreferencesFor {
            product: product.clone(),
            place: rooting.place(workspace),
        };
        let (writer, mut writes) = mpsc::unbounded_channel();
        let connection = sessions.clone();
        tokio::spawn(async move {
            while let Some(edit) = writes.recv().await {
                match edit {
                    Edit::Sidebar(shown) => {
                        if let Err(error) = connection.call(SetSidebar(shown)).await {
                            failed(error.to_string());
                        }
                    }
                    Edit::Flush(done) => drop(done.send(())),
                }
            }
        });
        let mut prefs = Self::new(move |edit| drop(writer.send(edit)));
        let read = tokio::try_join!(
            sessions.subscribe_selection(request),
            sessions.subscribe_recent(),
            sessions.call(Sidebar)
        );
        let ((last, mut selections), (recent, mut choices), sidebar) = match read {
            Ok(read) => read,
            Err(error) => return (prefs, Some(format!("Could not read preferences: {error}"))),
        };
        let updates = prefs.saved.clone();
        updates.send_replace(Preferences {
            last,
            recent,
            sidebar,
        });
        let following = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Ok(last) = selections.recv() => updates.send_modify(|prefs| prefs.last = last),
                    Ok(push) = choices.recv() => updates.send_modify(|prefs| RecentPush::apply(&mut prefs.recent, push)),
                    else => break,
                }
            }
        });
        prefs.following = Some(AbortOnDropHandle::new(following));
        (prefs, None)
    }

    pub fn local(
        sessions: &Own,
        opened: skyhook::db::DbResult<Local>,
        failed: impl Fn(String) + Send + 'static,
    ) -> (Self, Option<String>) {
        enum Write {
            Selected(Selection),
            Terminal(Edit),
        }
        let (writer, mut writes) = mpsc::unbounded_channel();
        let terminal = writer.clone();
        let prefs = Self::new(move |edit| drop(terminal.send(Write::Terminal(edit))));
        let local = match opened {
            Ok(local) => local,
            Err(error) => return (prefs, Some(format!("Could not read preferences: {error}"))),
        };
        let updates = prefs.saved.clone();
        let warning = match local.load() {
            Ok(saved) => {
                updates.send_replace(saved);
                None
            }
            Err(error) => Some(format!("Could not read preferences: {error}")),
        };
        sessions.on_selection(move |_, _, selection| drop(writer.send(Write::Selected(selection))));
        tokio::task::spawn_blocking(move || {
            while let Some(write) = writes.blocking_recv() {
                let result = match write {
                    Write::Selected(selection) => local.submit(&selection).map(|()| {
                        updates.send_modify(|prefs| {
                            RecentPush::apply(
                                &mut prefs.recent,
                                RecentPush::Used(selection.choice.clone()),
                            );
                            prefs.last = Some(selection);
                        });
                    }),
                    Write::Terminal(Edit::Sidebar(shown)) => local.sidebar(shown),
                    Write::Terminal(Edit::Flush(done)) => {
                        let _ = done.send(());
                        continue;
                    }
                };
                if let Err(error) = result {
                    failed(error.to_string());
                }
            }
        });
        (prefs, warning)
    }

    pub fn toggle_sidebar(&self) {
        let shown = !self.saved.borrow().sidebar;
        self.saved.send_modify(|saved| saved.sidebar = shown);
        (self.send)(Edit::Sidebar(shown));
    }

    pub fn flushed(&self) -> impl Future<Output = ()> + Send + use<> {
        let send = self.send.clone();
        async move {
            let (done, wait) = oneshot::channel();
            send(Edit::Flush(done));
            let _ = wait.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn transient() -> Self {
        Self::new(|_| {})
    }
}
