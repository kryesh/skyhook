//! A job's output schema in the display protocol. The built-in read schemas
//! are part of the protocol version in this order. In JSON the schema always
//! stands alone, including in a journal export.
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
use skyhook_tools::reads::ReadTool;
use std::sync::Arc;

const READS: [ReadTool; 3] = [ReadTool::Read, ReadTool::Glob, ReadTool::Search];

pub(super) fn serialize<S: Serializer>(
    schema: &Option<Arc<Value>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if !serializer.is_human_readable()
        && let Some(schema) = schema
    {
        for (index, tool) in READS.iter().enumerate() {
            let shared = tool.result_schema();
            // Live records share the allocation; a page read back from the
            // journal may have been written by a different version.
            if Arc::ptr_eq(schema, shared) || identical(schema, shared) {
                return serializer.serialize_bytes(&[index as u8]);
            }
        }
    }
    schema.serialize(serializer)
}

/// Value's equality ignores object order, even in nested schemas.
fn identical(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((key, a), (other, b))| key == other && identical(a, b))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| identical(a, b))
        }
        _ => a == b,
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Arc<Value>>, D::Error> {
    // A flattened JobCreated buffers its fields, losing the format flag. Binary
    // is distinct from every JSON value even there. Read inline schemas directly
    // instead of buffering the whole tree to try two untagged alternatives.
    struct Schema;
    impl<'de> de::Visitor<'de> for Schema {
        type Value = Option<Arc<Value>>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a job output schema or reference")
        }

        fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
            if let [index] = bytes
                && let Some(tool) = READS.get(*index as usize)
            {
                return Ok(Some(tool.result_schema().clone()));
            }
            Err(E::custom("unknown job schema"))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            Arc::deserialize(de::value::MapAccessDeserializer::new(map)).map(Some)
        }

        fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
            Ok(Some(Arc::new(value.into())))
        }

        fn visit_seq<S: de::SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
            Arc::deserialize(de::value::SeqAccessDeserializer::new(seq)).map(Some)
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
            Ok(Some(Arc::new(value.into())))
        }

        fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
            Ok(Some(Arc::new(value.into())))
        }

        fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
            Ok(Some(Arc::new(value.into())))
        }

        fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
            Ok(Some(Arc::new(value.into())))
        }
    }
    deserializer.deserialize_any(Schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{decode, encode};
    use crate::job::{JobSpec, tests::spec};
    use crate::session::SessionEvent;
    use skyhook_base::job::JobId;

    #[test]
    fn the_display_version_covers_the_referenced_schemas_in_order() {
        let schemas = READS.map(ReadTool::result_schema);
        let json = serde_json::to_vec(&schemas).unwrap();
        assert_eq!(
            skyhook_base::hex::Sha256::of(json).to_string(),
            "6e4689ccea26f81868154b93543b104bbc0238557c0fc8cb76191371e90fce93",
            "a change to a schema or its reference needs a new display version"
        );
    }

    #[test]
    fn live_and_journaled_reads_cross_by_reference_but_export_the_schema() {
        for tool in READS {
            let schema = tool.result_schema();
            let mut job = spec(tool.name());
            let without = encode(&job).unwrap().len();
            job.output_schema = Some(schema.clone());
            let created = SessionEvent::job_created(JobId::new(1).unwrap(), Arc::new(job.clone()));
            let export = serde_json::to_value(&created).unwrap();
            assert_eq!(&export["output_schema"], schema.as_ref());
            let saved: SessionEvent = serde_json::from_value(export).unwrap();
            let message = encode(&created).unwrap();
            assert_eq!(encode(&saved).unwrap(), message);
            let SessionEvent::JobCreated { spec, .. } = decode(&message).unwrap() else {
                panic!("not a creation");
            };
            let encoded = encode(&job).unwrap();
            assert!(encoded.len() <= without + 2);
            let decoded: JobSpec = decode(&encoded).unwrap();
            assert_eq!(decoded, job);
            assert_eq!(*spec, job);
            assert!(Arc::ptr_eq(
                decoded.output_schema.as_ref().unwrap(),
                spec.output_schema.as_ref().unwrap()
            ));
        }
    }

    #[test]
    fn a_different_schema_for_the_same_tool_keeps_its_contents_and_order() {
        let tool = ReadTool::Read;
        let mut reordered = tool.result_schema().clone();
        let properties = Arc::make_mut(&mut reordered)["oneOf"][0]["properties"]
            .as_object_mut()
            .unwrap();
        let kind = properties.shift_remove("kind").unwrap();
        properties.insert("kind".into(), kind);
        let mut changed = tool.result_schema().clone();
        Arc::make_mut(&mut changed)["oneOf"][0]["properties"]["kind"]["const"] = "text".into();
        for schema in [
            Some(reordered),
            Some(changed),
            Some(Arc::new(Value::Bool(false))),
            None,
        ] {
            let mut job = spec(tool.name());
            job.output_schema = schema;
            let decoded: JobSpec = decode(&encode(&job).unwrap()).unwrap();
            assert_eq!(
                serde_json::to_vec(&decoded).unwrap(),
                serde_json::to_vec(&job).unwrap()
            );
        }
    }
}
