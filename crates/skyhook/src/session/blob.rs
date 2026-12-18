//! Content-addressed prompt attachments, saved with their messages, and tool images,
//! stored independently. Requests load both by reference.

use skyhook_media::{Attachment, AttachmentRef, BlobDigest, BlobRef, ImageRef, TextRef};
use std::collections::BTreeMap;
use thiserror::Error;

use super::{Command, SessionError, SessionStore, core, db};
use skyhook_display::provider::protocol::ModelRequest;

pub(super) fn read_blob(
    db: &crate::db::Db,
    blob: BlobRef,
    limit: usize,
) -> Result<Vec<u8>, SessionError> {
    usize::try_from(blob.bytes)
        .ok()
        .filter(|&length| length <= limit)
        .ok_or(BlobError::TooLarge.at(blob.sha256))?;
    let bytes = db::verified_blob(db, blob.sha256)?;
    let bytes = bytes.map_err(|reason| reason.at(blob.sha256))?;
    if bytes.len() as u64 != blob.bytes {
        return Err(BlobError::LengthMismatch.at(blob.sha256));
    }
    Ok(bytes)
}

/// Why a stored blob cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum BlobError {
    #[error("is missing")]
    Missing,
    #[error("failed its content hash check")]
    HashMismatch,
    #[error("exceeds its byte limit")]
    TooLarge,
    #[error("does not match its byte length")]
    LengthMismatch,
    #[error("is not the image format it was stored as")]
    UnsupportedImage,
}

impl BlobError {
    fn at(self, digest: BlobDigest) -> SessionError {
        SessionError::Blob {
            digest,
            reason: self,
        }
    }
}

/// The bytes a submission journals once, even where several parts name them.
#[derive(Default)]
pub(super) struct Attachments(BTreeMap<BlobDigest, Attachment>);

impl Attachments {
    fn bytes(attachment: &Attachment) -> &[u8] {
        match attachment {
            Attachment::Text { content, .. } => content.as_bytes(),
            Attachment::Image { image, .. } => image.bytes(),
        }
    }

    pub(super) fn prepare(&mut self, attachment: Attachment) -> AttachmentRef {
        let file = attachment.file().map(|file| file.display().to_string());
        let blob = BlobRef::of(Self::bytes(&attachment));
        let part = match &attachment {
            Attachment::Text { .. } => AttachmentRef::Text(TextRef { file, blob }),
            Attachment::Image { image, .. } => AttachmentRef::Image(ImageRef {
                file,
                format: image.format(),
                blob,
            }),
        };
        self.0.entry(blob.sha256).or_insert(attachment);
        part
    }

    pub(super) fn insert(self, db: &crate::db::Db) -> crate::db::DbResult<()> {
        for (digest, attachment) in self.0 {
            db::insert_blob(db, digest, Self::bytes(&attachment))?;
        }
        Ok(())
    }
}

impl SessionStore {
    /// Store bytes in the content-addressed blob store.
    pub(crate) async fn store_blob(&self, bytes: &[u8]) -> Result<BlobRef, SessionError> {
        let blob = BlobRef::of(bytes);
        let bytes = bytes.to_vec();
        // A blob the journal cannot take stops the session, as an append does.
        let insert = move |writer: &mut core::Writer| {
            writer.shared.read().admits(Command::Journal)?;
            writer.write(|db, _| Ok(db::insert_blob(db, blob.sha256, &bytes)?))
        };
        self.inner.core.call(insert).await??;
        Ok(blob)
    }
    /// The bytes of `blob`, which the session's own journal holds, checked against its
    /// digest and length: what a viewer of the session reads of an attachment or an image.
    /// Bounded as a request's blobs are.
    pub(crate) async fn blob(&self, blob: BlobRef) -> Result<Vec<u8>, SessionError> {
        let limit = skyhook_media::MAX_BLOB_BYTES as usize;
        self.snapshot(move |db| read_blob(db, blob, limit)).await
    }

    pub(crate) async fn store_image(
        &self,
        file: Option<String>,
        image: &skyhook_media::Image,
    ) -> Result<ImageRef, SessionError> {
        Ok(ImageRef {
            file,
            format: image.format(),
            blob: self.store_blob(image.bytes()).await?,
        })
    }

    /// Load every blob a request references so providers can encode it. Blobs in
    /// `cache` are not read again; afterwards it holds exactly this request's blobs.
    pub async fn load_blobs(
        &self,
        request: &mut ModelRequest,
        cache: &mut skyhook_media::LoadedBlobs,
    ) -> Result<(), SessionError> {
        use skyhook_media::{ImageFormat, MAX_BLOB_BYTES};
        // Image blobs carry the format they must sniff as; text blobs carry none.
        let mut blobs = Vec::new();
        use skyhook_display::provider::protocol::{Message, UserContent};
        for message in request.messages() {
            match message {
                Message::User(content) => {
                    blobs.extend(content.iter().filter_map(|item| match item {
                        UserContent::Attachment {
                            attachment: AttachmentRef::Text(text),
                        } => Some((text.blob, None)),
                        UserContent::Attachment {
                            attachment: AttachmentRef::Image(image),
                        } => Some((image.blob, Some(image.format))),
                        _ => None,
                    }));
                }
                Message::Tool(results) => blobs.extend(
                    results
                        .iter()
                        .flat_map(|result| &result.images)
                        .map(|image| (image.blob, Some(image.format))),
                ),
                Message::Assistant(_) => {}
            }
        }
        // A blob a text also references is exempt from sniffing.
        blobs.sort_by_key(|(_, format)| format.is_none());
        let blobs: BTreeMap<_, _> = blobs.into_iter().collect();
        let missing: Vec<_> = blobs
            .keys()
            .filter(|blob| !cache.contains(blob))
            .copied()
            .collect();
        if !missing.is_empty() {
            // One bound for every blob loaded into a request, text or image.
            let limit = MAX_BLOB_BYTES as usize;
            let read = move |db: &crate::db::Db| {
                let read = |blob| Ok((blob, read_blob(db, blob, limit)?));
                missing.into_iter().map(read).collect::<Result<Vec<_>, _>>()
            };
            for (blob, bytes) in self.snapshot(read).await? {
                cache.insert(blob, bytes);
            }
        }
        let mut loaded = skyhook_media::LoadedBlobs::default();
        for (blob, format) in blobs {
            let bytes = cache.shared(&blob).expect("referenced blobs are loaded");
            if format.is_some_and(|format| ImageFormat::sniff(&bytes) != Some(format)) {
                return Err(BlobError::UnsupportedImage.at(blob.sha256));
            }
            loaded.insert(blob, bytes);
        }
        cache.clone_from(&loaded);
        request.blobs = loaded;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A viewer reads a blob the session stored, checked against its reference, and is
    /// refused one it never stored as missing.
    #[tokio::test]
    async fn a_stored_blob_reads_back_and_an_unknown_one_is_missing() {
        let fixture = crate::tests::TestRuntime::new().await;
        let image = crate::tests::png_bytes(b"shown");
        let stored = fixture.store.store_blob(&image).await.unwrap();
        assert_eq!(fixture.store.blob(stored).await.unwrap(), image);
        let unknown = BlobRef::of(b"never stored");
        let missing = fixture.store.blob(unknown).await.unwrap_err();
        assert!(
            matches!(
                missing,
                SessionError::Blob {
                    digest,
                    reason: BlobError::Missing
                } if digest == unknown.sha256
            ),
            "{missing:?}"
        );
    }
}
