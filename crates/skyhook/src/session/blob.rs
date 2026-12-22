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
pub(super) struct Attachments(BTreeMap<BlobDigest, Vec<u8>>);

impl Attachments {
    pub(super) fn prepare(&mut self, attachment: Attachment) -> AttachmentRef {
        let file = attachment.file().map(|file| file.display().to_string());
        let (bytes, format) = match attachment {
            Attachment::Text { content, .. } => (content.into_bytes(), None),
            Attachment::Image { image, .. } => {
                let format = image.format();
                (image.into_bytes(), Some(format))
            }
        };
        let blob = BlobRef::of(&bytes);
        let part = match format {
            None => AttachmentRef::Text(TextRef { file, blob }),
            Some(format) => AttachmentRef::Image(ImageRef { file, format, blob }),
        };
        self.0.entry(blob.sha256).or_insert(bytes);
        part
    }

    pub(super) fn insert(self, db: &crate::db::Db) -> crate::db::DbResult<()> {
        for (digest, bytes) in self.0 {
            db::insert_blob(db, digest, bytes)?;
        }
        Ok(())
    }
}

impl SessionStore {
    /// Store bytes in the content-addressed blob store.
    pub(crate) async fn store_blob(
        &self,
        bytes: impl Into<Vec<u8>>,
    ) -> Result<BlobRef, SessionError> {
        let bytes = bytes.into();
        let blob = BlobRef::of(&bytes);
        // A blob the journal cannot take stops the session, as an append does.
        let insert = move |writer: &mut core::Writer| {
            writer.shared.read().admits(Command::Journal)?;
            writer.write(|db, _| Ok(db::insert_blob(db, blob.sha256, bytes)?))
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
        image: skyhook_media::Image,
    ) -> Result<ImageRef, SessionError> {
        Ok(ImageRef {
            file,
            format: image.format(),
            blob: self.store_blob(image.into_bytes()).await?,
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
        // Text exempts the same blob from sniffing, regardless of reference order.
        // Otherwise, as for fitting, the last image reference supplies the format.
        let mut blobs = BTreeMap::new();
        for (blob, image) in request.attachments() {
            let format = image.map(|image| image.format);
            let required = blobs.entry(blob).or_insert(format);
            if required.is_some() {
                *required = format;
            }
        }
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
        for (blob, format) in &blobs {
            if let Some(format) = format {
                let bytes = cache.get(blob).expect("referenced blobs are loaded");
                if ImageFormat::sniff(bytes) != Some(*format) {
                    return Err(BlobError::UnsupportedImage.at(blob.sha256));
                }
            }
        }
        cache.retain(|blob| blobs.contains_key(blob));
        request.blobs = cache.clone();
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
        let stored = fixture.store.store_blob(image.as_slice()).await.unwrap();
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
