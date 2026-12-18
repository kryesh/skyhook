//! The one encoding a display value takes to cross to another process: MessagePack,
//! with structs as maps of their field names, as several of the values that cross are
//! told apart by the names their fields have, or by which are absent. It is the
//! display's own; nothing is shared with the execution protocol but the library. It
//! bounds no value's size: a prompt carries as many attachments as its sender gives
//! it, and how a large message travels is its connection's to decide.
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("a display value did not encode: {0}")]
    Encode(#[source] rmp_serde::encode::Error),
    /// Told as the decoder's own reason: a value refusing what it was sent, such as an
    /// attachment refusing its image, says what a person can act on.
    #[error(transparent)]
    Decode(rmp_serde::decode::Error),
}

pub fn encode(value: &impl Serialize) -> Result<Vec<u8>, CodecError> {
    let mut message = Vec::new();
    write(&mut message, value)?;
    Ok(message)
}

/// Append `value` to `message`, as [`encode`] gives it.
pub fn write(message: &mut Vec<u8>, value: &impl Serialize) -> Result<(), CodecError> {
    let mut serializer = rmp_serde::Serializer::new(message).with_struct_map();
    value.serialize(&mut serializer).map_err(CodecError::Encode)
}

/// The value `message` encodes, checked as the type checks one it constructs.
pub fn decode<'a, T: Deserialize<'a>>(message: &'a [u8]) -> Result<T, CodecError> {
    skyhook_base::msgpack::decode(message).map_err(CodecError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{QuestionAnswer, QuestionReply};
    use crate::identity::{AgentId, SessionId};
    use crate::job::JobView;
    use crate::provider::ProviderErrorKind;
    use crate::provider::protocol::{BlockRef, ItemKind, LiveBlock};
    use crate::session::{
        Failure, JournalFailure, ObservationSnapshot, ObservedResponse, SessionPhase, Settlement,
        TurnFailure,
    };
    use crate::{Operation, Output, Prompt};
    use serde::de::DeserializeOwned;
    use skyhook_media::{Attachment, ImageFormat};

    fn crossed<T: Serialize + DeserializeOwned>(value: &T) -> T {
        decode(&encode(value).unwrap()).unwrap()
    }

    /// A prompt's image crosses as its own bytes, raw, and is the image it was; bytes
    /// sent as an image that they are not are refused as the command line refuses that
    /// file, by its name.
    #[tokio::test]
    async fn a_prompt_crosses_with_its_image_as_raw_bytes_that_prove_it() {
        let noise: Vec<u8> = crate::tests::noise_bytes().take(4096).collect();
        let image = crate::tests::png(&noise).await;
        let size = image.bytes().len();
        let prompt = Prompt {
            text: "look".to_owned(),
            attachments: vec![Attachment::Image {
                file: Some("shot.png".into()),
                image,
            }],
            choice: None,
            mode: None,
        };
        let message = encode(&prompt).unwrap();
        assert!(
            message.len() < size + 128,
            "{} bytes for {size}",
            message.len()
        );
        let decoded: Prompt = decode(&message).unwrap();
        assert_eq!(decoded.attachments, prompt.attachments);
        #[derive(Serialize)]
        struct Forged {
            format: ImageFormat,
            #[serde(with = "serde_bytes")]
            bytes: Vec<u8>,
        }
        #[derive(Serialize)]
        enum Sent {
            Image { file: &'static str, image: Forged },
        }
        let oversized = [crate::tests::png_bytes(b""), vec![0; 8 << 20]].concat();
        for (format, bytes, refused) in [
            (
                ImageFormat::Gif,
                crate::tests::animated_gif(),
                "shot: image data may animate; only a still image is accepted",
            ),
            (
                ImageFormat::Jpeg,
                crate::tests::png_bytes(b""),
                "shot: image data is not the JPEG it was sent as",
            ),
            (
                ImageFormat::Png,
                b"not an image".to_vec(),
                "shot: data is not a supported image (PNG, JPEG, GIF or WebP)",
            ),
            (
                ImageFormat::Png,
                oversized,
                "File is too large to attach; ask the agent to read it instead",
            ),
        ] {
            let image = Forged { format, bytes };
            let sent = Sent::Image {
                file: "shot",
                image,
            };
            let decoded = decode::<Attachment>(&encode(&sent).unwrap());
            assert_eq!(decoded.unwrap_err().to_string(), refused);
        }
    }

    /// What is told apart by its fields' names, or by which are absent, crosses as
    /// itself: an untagged answer of two choices, which in its fields' order alone
    /// reads as a commented one, and a job's view with a present `null` result and
    /// nothing else.
    #[test]
    fn values_told_apart_by_their_fields_names_cross_as_themselves() {
        let commented = QuestionAnswer::Commented {
            answer: "a".into(),
            comment: "b".into(),
        };
        let answers: QuestionReply = [
            (
                "Which?",
                QuestionAnswer::Selected(vec!["a".into(), "b".into()]),
            ),
            ("Why?", commented),
        ]
        .map(|(header, answer)| (header.parse().unwrap(), answer))
        .into();
        assert_eq!(crossed(&answers), answers);
        let view = JobView {
            result: Some(serde_json::Value::Null),
            ..JobView::default()
        };
        let (files, next_byte) = (Vec::new(), Some(4096));
        let reply: <Output as Operation>::Reply = crate::Inspected {
            view,
            files,
            next_byte,
        };
        assert_eq!(crossed(&reply), reply);
    }

    /// A snapshot crosses as its folds read it: a response under its agent and
    /// request, settled by a provider's failure, and the journal failure that stopped
    /// the session, which the other process is told of as its text.
    #[test]
    fn a_snapshot_crosses_as_its_folds_read_it() {
        let key = (AgentId::root(SessionId::from_bytes([1; 16])), 7.into());
        let failure = Failure::Provider("down".into(), ProviderErrorKind::Transport);
        let response = ObservedResponse::Settled {
            blocks: vec![LiveBlock {
                block: BlockRef::single("text"),
                kind: ItemKind::Text,
                text: "partial".into(),
                began: 0,
            }],
            how: Settlement::Failed(TurnFailure::Failed(failure)),
        };
        let mut snapshot = ObservationSnapshot {
            phase: SessionPhase::Failed(JournalFailure::from("the journal failed".to_owned())),
            ..ObservationSnapshot::default()
        };
        (snapshot.views.responses).insert(key.clone(), response.clone());
        let decoded = crossed(&snapshot);
        let read = &decoded.views.responses[&key];
        assert_eq!(read.blocks(), response.blocks());
        assert_eq!(read.settlement(), response.settlement());
        let told = |phase: &SessionPhase| phase.failure().map(ToString::to_string);
        assert_eq!(told(&decoded.phase), told(&snapshot.phase));
    }
}
