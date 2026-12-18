//! The images the screen shows of the session it shows, each read once while it shows the
//! session and drawn from the page's own memory however often it is drawn: an image the
//! session holds, by its blob from its journal, and a file a text names, read from the
//! session's root a page at a time. A read that fails is asked again once what it is read
//! from can be reached again: the session joined again, or its root readable again.

use std::collections::BTreeMap;

use leptos::prelude::*;
use skyhook_base::files::ReadFrom;
use skyhook_display::Blob;
use skyhook_media::ImageRef;

use crate::components::object_url;
use crate::conversation::pictures::Fetch;

use super::{Live, workspace::read_pages};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// An image the session holds.
    Held(ImageRef),
    /// A file of the session's root, by the path a text names it by.
    File(String),
}

/// One image: where it is drawn from once read, and where its read stands.
struct Read {
    url: RwSignal<Option<String>>,
    fetch: Fetch,
}

#[derive(Clone, Copy)]
pub struct Pictures {
    live: Live,
    held: StoredValue<BTreeMap<Source, Read>, LocalStorage>,
    /// Where each image's signal is made, so it lasts as long as the screen holds it, not
    /// as long as what first drew it.
    owner: StoredValue<Owner, LocalStorage>,
    tasks: crate::page::Tasks,
}

impl Pictures {
    /// The images of the session `live` holds, let go of with the owner running now.
    pub fn new(live: Live) -> Self {
        let held = StoredValue::new_local(BTreeMap::<Source, Read>::new());
        on_cleanup(move || {
            for read in held
                .try_update_value(std::mem::take)
                .unwrap_or_default()
                .values()
            {
                if let Some(Some(url)) = read.url.try_get_untracked() {
                    let _ = web_sys::Url::revoke_object_url(&url);
                }
            }
        });
        Self {
            live,
            held,
            owner: StoredValue::new_local(Owner::current().expect("a screen is drawn by an owner")),
            tasks: crate::page::Tasks::here(),
        }
    }

    /// Where `source` is drawn from, once read: read now unless it was or is being read, and
    /// where it could not be read, again once what it is read from can be reached again, for
    /// as long as what asks stands.
    pub fn shown(self, source: Source) -> Signal<Option<String>> {
        let url = self.held.try_update_value(|held| {
            let owner = self.owner.get_value();
            let read = held.entry(source.clone()).or_insert_with(|| Read {
                url: owner.with(|| RwSignal::new(None)),
                fetch: Fetch::Unread,
            });
            read.url
        });
        let Some(url) = url else {
            return Signal::stored(None);
        };
        // An image the session holds is read from its journal, which needs the session
        // joined, not its root.
        let reached = match source {
            Source::Held(_) => self.live.joins,
            Source::File(_) => self.live.readable,
        };
        Effect::new(move |_| {
            if let Some(reached) = reached.get() {
                self.read(reached, source.clone());
            }
        });
        url.into()
    }

    /// Read `source`, what it is read from reached for the `reached`th time, unless its read
    /// stands against it.
    fn read(self, reached: u64, source: Source) {
        let Some(viewer) = self.live.viewer() else {
            return;
        };
        let asked = self.held.try_update_value(|held| {
            let read = held.get_mut(&source)?;
            read.fetch.ask(reached).then_some(read.url)
        });
        let Some(Some(url)) = asked else {
            return;
        };
        self.tasks.spawn(async move {
            let made = match &source {
                Source::Held(image) => {
                    let bytes = viewer.call(Blob { blob: image.blob }).await;
                    let media = skyhook_base::enums::NamedEnum::as_str(image.format);
                    bytes.ok().and_then(|bytes| object_url(&bytes, media))
                }
                // The browser tells what image the bytes are, or that they are none.
                Source::File(path) => {
                    let mut held = Vec::new();
                    let read =
                        read_pages(&viewer, path, ReadFrom::Start, |page| page.onto(&mut held));
                    read.await.ok().and_then(|()| object_url(&held, ""))
                }
            };
            self.held.try_update_value(|held| {
                if let Some(read) = held.get_mut(&source) {
                    read.fetch = match made {
                        Some(_) => Fetch::Read,
                        None => Fetch::Failed(reached),
                    };
                }
            });
            if let Some(made) = made {
                url.try_set(Some(made));
            }
        });
    }
}
