//! The images one provider context sends, fitted to its model's limits.

use std::collections::{BTreeMap, btree_map::Entry};

use crate::provider::codec::common::{EncodedImage, Prepared, PreparedImages, blob_error};
use skyhook_display::provider::{ProviderError, ProviderErrorKind, protocol::ModelRequest};
use skyhook_media::{BlobDigest, ImageLimits};

/// Prepared copies by stored original. A context sends to one model, so each
/// original is fitted once while the context still references it, and one that
/// cannot be fitted stays omitted rather than failing every request.
#[derive(Debug, Default)]
pub(crate) struct FittedImages(BTreeMap<BlobDigest, Prepared>);

impl FittedImages {
    /// Fit each image `request` references that is not fitted yet, and forget the
    /// ones it no longer references.
    pub(crate) async fn refresh(
        &mut self,
        request: &ModelRequest,
        limits: ImageLimits,
    ) -> Result<(), ProviderError> {
        for prepared in self.0.values_mut() {
            prepared.referenced = false;
        }
        // On repeated references the last format wins, as in blob loading.
        for image in request.images().rev() {
            let slot = match self.0.entry(image.blob.sha256) {
                Entry::Occupied(mut slot) => {
                    slot.get_mut().referenced = true;
                    continue;
                }
                Entry::Vacant(slot) => slot,
            };
            let original = request.blobs.image(image).map_err(blob_error)?;
            let fitted = tokio::task::spawn_blocking(move || {
                original.fit(limits).map(|image| EncodedImage {
                    format: image.format(),
                    data: image.base64(),
                })
            });
            let image = fitted.await.map_err(|error| {
                ProviderErrorKind::Internal.error(format!("image fitting stopped: {error}"))
            })?;
            slot.insert(Prepared {
                image,
                referenced: true,
            });
        }
        self.0.retain(|_, prepared| prepared.referenced);
        Ok(())
    }

    pub(crate) fn prepared(&self) -> PreparedImages<'_> {
        PreparedImages::new(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::codec::{
        Codec, chat_completions,
        common::tests::{LIMITS, image, request, tool_result},
    };
    use crate::tests::entries;
    use skyhook_media::FitError;

    #[tokio::test]
    async fn images_fit_once_while_referenced() {
        let png = image();
        let mut request = request("model");
        let result = tool_result(
            "call",
            "read",
            serde_json::json!({}),
            vec![png.clone()],
            false,
        );
        request.context = entries(vec![result]);
        request.blobs.insert(png.blob, crate::tests::png_bytes(b""));
        let mut images = FittedImages::default();
        // An image whose blob the request does not carry fails the request.
        let unloaded = ModelRequest {
            blobs: Default::default(),
            ..request.clone()
        };
        let missing = images.refresh(&unloaded, LIMITS).await.unwrap_err();
        assert_eq!(missing.kind(), ProviderErrorKind::InvalidRequest);
        // Whether the image is omitted as undecodable, once prepared.
        let omitted = |images: &FittedImages| {
            images.prepared().get(&png).map(|prepared| match prepared {
                Ok(_) => false,
                Err(reason) => matches!(reason, FitError::Invalid(_)),
            })
        };
        images.refresh(&request, LIMITS).await.unwrap();
        assert_eq!(omitted(&images), Ok(false));
        // A referenced original is never fitted again, so bytes it no longer
        // decodes from are not read.
        request
            .blobs
            .insert(png.blob, b"\x89PNG\r\n\x1a\nbroken".to_vec());
        images.refresh(&request, LIMITS).await.unwrap();
        assert_eq!(omitted(&images), Ok(false));
        // An unreferenced original is forgotten, and fitted afresh once referenced again.
        let referenced = std::mem::take(&mut request.context);
        images.refresh(&request, LIMITS).await.unwrap();
        assert!(omitted(&images).is_err());
        request.context = referenced;
        images.refresh(&request, LIMITS).await.unwrap();
        assert_eq!(omitted(&images), Ok(true));
        // An omitted image is sent as a note in its place rather than failing
        // the request.
        let chat = Codec::ChatCompletions(chat_completions::Dialect::compatible());
        let encoded = chat.encode(&request, images.prepared(), &"c".parse().unwrap());
        let body = serde_json::Value::Object(encoded.unwrap().body).to_string();
        assert!(body.contains("not sent: image data is invalid"), "{body}");
    }
}
