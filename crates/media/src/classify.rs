//! The one rule for what bytes are: a supported image's signature means an image, which
//! must decode; a NUL byte or invalid UTF-8 means binary, even in valid UTF-8 for a NUL;
//! the rest is text.

use super::{DecodeError, Image, ImageFormat, MAX_IMAGE_BYTES};

/// Classify `bytes` whole, which become the image or the text they are.
pub async fn classify(bytes: Vec<u8>) -> Result<Finished, DecodeError> {
    if ImageFormat::sniff(&bytes).is_some() {
        return Image::decode(bytes).await.map(Finished::Image);
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Finished::Text(text),
        Ok(_) | Err(_) => Finished::Binary,
    })
}

/// Bytes classified as they arrive. Text is handed back as it completes; an image's bytes
/// are kept, within [`MAX_IMAGE_BYTES`], until it decodes at the end.
pub struct Classifier(State);

impl Default for Classifier {
    fn default() -> Self {
        Self(State::Opening(Vec::new()))
    }
}

enum State {
    /// Fewer bytes than an image signature takes.
    Opening(Vec<u8>),
    /// Text so far, and a sequence the last chunk split.
    Text(Vec<u8>),
    Image(Vec<u8>),
    Binary,
}

/// What a chunk showed of the bytes so far.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Undecided, or an image whose bytes are kept.
    Pending,
    /// Text: what the chunk completed of it.
    Text(String),
    Binary,
}

/// What the bytes were, once they end.
#[derive(Debug, PartialEq, Eq)]
pub enum Finished {
    /// Text: what no chunk handed back of it.
    Text(String),
    Image(Image),
    Binary,
}

impl Classifier {
    pub fn push(&mut self, chunk: Vec<u8>) -> Result<Step, DecodeError> {
        let bytes = match &mut self.0 {
            State::Opening(opening) => {
                let bytes = join(opening, chunk);
                if bytes.len() < ImageFormat::SIGNATURE_BYTES {
                    *opening = bytes;
                    return Ok(Step::Pending);
                }
                if ImageFormat::sniff(&bytes).is_some() {
                    if bytes.len() as u64 > MAX_IMAGE_BYTES {
                        return Err(DecodeError::TooLarge);
                    }
                    self.0 = State::Image(bytes);
                    return Ok(Step::Pending);
                }
                bytes
            }
            State::Text(pending) => join(pending, chunk),
            State::Image(image) => {
                if (image.len() + chunk.len()) as u64 > MAX_IMAGE_BYTES {
                    return Err(DecodeError::TooLarge);
                }
                image.extend(chunk);
                return Ok(Step::Pending);
            }
            State::Binary => return Ok(Step::Binary),
        };
        let Some((text, pending)) = text(bytes) else {
            self.0 = State::Binary;
            return Ok(Step::Binary);
        };
        self.0 = State::Text(pending);
        Ok(Step::Text(text))
    }

    pub async fn finish(self) -> Result<Finished, DecodeError> {
        match self.0 {
            State::Opening(opening) => classify(opening).await,
            // A sequence still split at the end is not text.
            State::Text(pending) if pending.is_empty() => Ok(Finished::Text(String::new())),
            State::Image(image) => Image::decode(image).await.map(Finished::Image),
            State::Text(_) | State::Binary => Ok(Finished::Binary),
        }
    }
}

/// Only a split signature or character needs the chunk copied.
fn join(prefix: &mut Vec<u8>, chunk: Vec<u8>) -> Vec<u8> {
    if prefix.is_empty() {
        return chunk;
    }
    prefix.extend(chunk);
    std::mem::take(prefix)
}

/// The text completed and any partial character at the end, or neither for binary.
fn text(bytes: Vec<u8>) -> Option<(String, Vec<u8>)> {
    if bytes.contains(&0) {
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Some((text, Vec::new())),
        Err(error) if error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            let pending = bytes.split_off(valid);
            let text = String::from_utf8(bytes).expect("a validated UTF-8 prefix");
            Some((text, pending))
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::assert_matches;

    #[tokio::test]
    async fn classification_decodes_images_and_treats_nul_as_binary() {
        let png = crate::tests::png(b"\0").await;
        let classified = classify(png.bytes().to_vec()).await.unwrap();
        assert_eq!(classified, Finished::Image(png));
        assert_matches!(
            classify(b"\x89PNG\r\n\x1a\ntext".to_vec()).await,
            Err(DecodeError::Invalid(_))
        );
        for text in ["", "text"] {
            assert_matches!(
                classify(text.as_bytes().to_vec()).await.unwrap(),
                Finished::Text(classified) if classified == text
            );
        }
        for binary in [&b"text\0"[..], b"\xff", b"split \xe2\x82"] {
            assert_eq!(classify(binary.to_vec()).await.unwrap(), Finished::Binary);
        }
    }

    /// Chunks decide as the whole does: text is handed back as each completes it, a
    /// signature split across chunks still names an image, and an image is bounded.
    #[tokio::test]
    async fn chunks_classify_as_their_whole() {
        let mut classifier = Classifier::default();
        let mut steps = Vec::new();
        for chunk in [
            &b"text \xe2"[..],
            b"\x82\xac and more\xf0\x9f",
            b"\xa6",
            b"\x80 text",
        ] {
            steps.push(classifier.push(chunk.to_vec()).unwrap());
        }
        assert_eq!(
            steps,
            [
                Step::Pending,
                Step::Text("text \u{20ac} and more".into()),
                Step::Text(String::new()),
                Step::Text("🦀 text".into())
            ]
        );
        assert_matches!(classifier.finish().await, Ok(Finished::Text(rest)) if rest.is_empty());
        let mut classifier = Classifier::default();
        assert_eq!(
            classifier.push(b"long enough text".to_vec()).unwrap(),
            Step::Text("long enough text".into())
        );
        assert_eq!(classifier.push(b"\0".to_vec()).unwrap(), Step::Binary);
        let png = crate::tests::png(b"").await;
        let mut classifier = Classifier::default();
        for chunk in png.bytes().chunks(5) {
            assert_eq!(classifier.push(chunk.to_vec()).unwrap(), Step::Pending);
        }
        assert_matches!(classifier.finish().await, Ok(Finished::Image(image)) if image == png);
        let mut classifier = Classifier::default();
        classifier.push(png.bytes().to_vec()).unwrap();
        let rest = vec![0; MAX_IMAGE_BYTES as usize];
        assert_matches!(classifier.push(rest), Err(DecodeError::TooLarge));
    }
}
