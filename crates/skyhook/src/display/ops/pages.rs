//! The pages a product shows of its sessions: an open session's views, and its saved
//! sessions read without opening them.
use crate::agent::SessionHandle;
use crate::display::local::{Sessions, Viewer};
use crate::product::SessionExtension;
use skyhook_display::product::page::Page;
use skyhook_display::{Inspect, PageRead, PageRev, Paged, Survey};
use skyhook_display::{Perform, Refusal};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// How long a product may take to read one page.
const REFRESH: Duration = Duration::from_secs(10);

/// The product's page asked for, unless the viewer holds it.
impl Perform<Viewer> for Paged {
    async fn perform(self, on: &Viewer) -> Result<PageRead, Refusal> {
        let open = on.open();
        open.pages.read(&*open.extension, &open.session, self).await
    }
}

impl Perform<Sessions> for Survey {
    async fn perform(self, on: &Sessions) -> Result<Page, Refusal> {
        let held = on.product(&self.product)?;
        let kept = on.host().kept(None).await?.into_iter();
        let ids = kept.filter(|kept| kept.product == self.product);
        let ids = ids.map(|kept| kept.session).collect();
        Ok(held.survey(on.host().sessions(), ids, self.open).await?)
    }
}

impl Perform<Sessions> for Inspect {
    async fn perform(self, on: &Sessions) -> Result<Page, Refusal> {
        let held = on.product(&on.kept(self.session).await?.product)?;
        let read = held.inspect(self.view, on.host().sessions(), self.session, self.open);
        Ok(read.await?)
    }
}

/// Each view of an open session as its product last supplied it. Holding them is what
/// reads one page at a time.
#[derive(Default)]
pub(in crate::display) struct Pages(tokio::sync::Mutex<HashMap<usize, (PageRev, Arc<Page>)>>);

impl Pages {
    pub(in crate::display) async fn read(
        &self,
        extension: &dyn SessionExtension,
        session: &SessionHandle,
        paged: Paged,
    ) -> Result<PageRead, Refusal> {
        let Paged { view, open, known } = paged;
        let mut supplied = self.0.lock().await;
        let refresh = extension.refresh(view, session.clone(), open);
        let Ok(page) = tokio::time::timeout(REFRESH, refresh).await else {
            return Err(Refusal::RefreshTimedOut);
        };
        let page = page?;
        // A product supplies the same page again for one that did not change.
        let rev = match supplied.get(&view) {
            Some((rev, held)) if Arc::ptr_eq(held, &page) => *rev,
            held => {
                let rev = PageRev(held.map_or(0, |(rev, _)| rev.0 + 1));
                supplied.insert(view, (rev, page.clone()));
                rev
            }
        };
        Ok(match known == Some(rev) {
            true => PageRead::Unchanged,
            false => PageRead::Changed { rev, page },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::local::{Sessions, tests::new};
    use crate::launch::tests::{hosting, producing, skyhook, startup, test_config};
    use crate::product::{HookFuture, SessionContext, SessionFactory};
    use crate::tests::bounded;
    use skyhook_display::product::page::Disclosed;
    use std::sync::Mutex;

    /// One view, showing the page it holds.
    struct Shows(Mutex<Arc<Page>>);

    impl SessionExtension for Shows {
        fn refresh(&self, _: usize, _: SessionHandle, _: Disclosed) -> HookFuture<'_, Arc<Page>> {
            let page = self.0.lock().unwrap().clone();
            Box::pin(async { Ok(page) })
        }
    }

    /// A product whose sessions each show what one [`Shows`] holds.
    struct Showing(Arc<Shows>);

    impl SessionFactory for Showing {
        fn prepare<'a>(
            &'a self,
            config: &'a mut crate::agent::HarnessConfig,
            _: SessionContext<'a>,
        ) -> HookFuture<'a, ()> {
            config.extension = self.0.clone();
            Box::pin(async { Ok(()) })
        }
    }

    /// A viewer is sent a page once: holding its revision, it is told the page is
    /// unchanged until the product supplies another, which takes another revision.
    #[tokio::test]
    async fn an_unchanged_page_answers_unchanged_for_the_revision_held() {
        let root = tempfile::tempdir().unwrap();
        let blank = || Arc::new(Page { blocks: Vec::new() });
        let product = Arc::new(Shows(Mutex::new(blank())));
        let startup = startup(root.path(), &test_config().into_runtime().unwrap());
        let startup = producing(startup, Arc::new(Showing(product.clone())));
        let viewer = new(&Sessions::own(skyhook(), startup, hosting(root.path()))).await;
        let read = async |known| {
            let paged = Paged {
                view: 0,
                open: Disclosed::default(),
                known,
            };
            bounded(viewer.call(paged)).await.unwrap()
        };
        let PageRead::Changed { rev: first, page } = read(None).await else {
            panic!("a viewer holding no page is sent it");
        };
        assert!(Arc::ptr_eq(&page, &product.0.lock().unwrap()));
        assert!(matches!(read(Some(first)).await, PageRead::Unchanged));
        *product.0.lock().unwrap() = blank();
        let PageRead::Changed { rev: second, .. } = read(Some(first)).await else {
            panic!("another page is sent");
        };
        assert_ne!(first, second);
        assert!(matches!(read(Some(second)).await, PageRead::Unchanged));
        viewer.session().shutdown().await.unwrap();
    }
}
