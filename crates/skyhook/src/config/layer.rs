//! Configuration documents layered: each a node tree that remembers where it was written,
//! merged by the named entries of the schema the result is decoded as
//! ([`named_keys`](skyhook_base::decode::named_keys)). A host layers whatever it keeps its
//! documents in by the one rule every configuration file is laid over another by
//! ([`lay`]), and every value it decodes knows the layer that wrote it.

use skyhook_base::decode::{
    Bound, Context, Decode, Diagnostics, Entry, Layer, Map, Node, Reach, Source, Value,
};
use skyhook_config::file::lay;

use super::{Refused, check::process_in};

/// One document's settings, each placed where the document writes it.
pub struct Written {
    pub entries: Map,
    /// Where the document starts.
    pub at: Source,
    pub layer: Layer,
}

/// The layers overlaid so far: each value still knows the document and the layer that
/// wrote it.
#[derive(Clone, Default)]
pub struct Merged {
    entries: Map,
    /// Where the last layer starts, which a refusal of the whole document names.
    at: Option<Source>,
    bound: Vec<Bound>,
}

impl Merged {
    /// Overlay `written`, each of its values marked as its layer's: an entry of a
    /// top-level map that `named` lists replaces the entry of that name whole and in its
    /// place, and entries of other names are retained. Any other top-level value, a map
    /// included, replaces the value before it.
    pub fn overlay(&mut self, written: Written, named: &[&str]) {
        let mut at = written.at.clone();
        at.layer = written.layer;
        self.at = Some(at);
        lay(&mut self.entries, written.entries, written.layer, named);
    }

    /// Overlay `written` as the document the keys `within` lead to within this one, by
    /// the rule [`overlay`](Self::overlay) lays a document over another: each of its
    /// layers sets the document's settings one at a time, as it sets the outer
    /// document's, rather than replacing the document whole.
    pub fn overlay_within(&mut self, within: &[&str], written: Written, named: &[&str]) {
        let mut entries = &mut self.entries;
        for key in within {
            if !matches!(
                entries.get(key),
                Some(Node {
                    value: Value::Map(_),
                    ..
                })
            ) {
                let at = Source {
                    layer: written.layer,
                    ..written.at.clone()
                };
                let value = Node {
                    value: Value::Map(Map::default()),
                    at: at.clone(),
                };
                entries.insert((*key).to_owned(), Entry { at, value });
            }
            let Some(Node {
                value: Value::Map(inner),
                ..
            }) = entries.get_mut(key)
            else {
                unreachable!("the key was just given a mapping");
            };
            entries = inner;
        }
        lay(entries, written.entries, written.layer, named);
    }

    /// Read what `bound` leads to on its machine alone, as the decode reads it.
    pub fn bind(&mut self, bound: Bound) {
        self.bound.push(bound);
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The merged document as `T`, refusing what `check` refuses of it, each where it is
    /// written, and whatever a value its user's layer writes has the decoding process
    /// consult beyond `reach` but where it is [bound](Self::bind). Defaults apply here, to
    /// what the layers left unset.
    pub fn decode<T: Decode>(
        &self,
        reach: Reach,
        check: impl FnOnce(&T) -> Vec<Refused>,
    ) -> Result<T, Diagnostics> {
        let root = Node {
            value: Value::Map(self.entries.clone()),
            at: self.at.clone().unwrap_or(Source::START),
        };
        process_in(&root, Context::reaching(reach, self.bound.clone()), check)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use std::path::Path;

    #[derive(Debug, serde::Serialize, Decode)]
    #[serde(default)]
    struct Example {
        models: IndexMap<String, Named>,
        roles: IndexMap<String, Named>,
        providers: IndexMap<String, Named>,
        limit: usize,
    }

    impl Default for Example {
        fn default() -> Self {
            Self {
                models: IndexMap::new(),
                roles: IndexMap::new(),
                providers: IndexMap::new(),
                limit: 1,
            }
        }
    }

    #[derive(Debug, serde::Serialize, Decode)]
    struct Named {
        value: usize,
        note: Option<String>,
        #[serde(skip)]
        #[decode(source)]
        source: Source,
    }

    fn layer(file: &str, text: &str) -> Written {
        let node = skyhook_config::yaml::read(text, Some(Path::new(file).into())).unwrap();
        let Value::Map(entries) = node.value else {
            panic!("{file} is a mapping");
        };
        Written {
            entries,
            at: node.at,
            layer: Layer::User,
        }
    }

    fn names(entries: &IndexMap<String, Named>) -> Vec<&str> {
        entries.keys().map(String::as_str).collect()
    }

    /// A named entry is replaced whole where it stood and others of its map are kept;
    /// any other value is replaced, a map as a whole. Each value keeps the document that
    /// wrote it, and defaults enter only once the layers are merged.
    #[test]
    fn named_entries_replace_whole_and_every_other_value_replaces() {
        let named = ["models", "roles"];
        let mut merged = Merged::default();
        assert!(merged.is_empty());
        merged.overlay(
            layer(
                "user",
                r#"
limit: 4
models:
  retained: {value: 1}
  changed: {value: 2, note: user}
roles:
  retained: {value: 3}
  changed: {value: 4, note: user}
providers:
  discarded: {value: 7}
"#,
            ),
            &named,
        );
        merged.overlay(
            layer(
                "workspace",
                r#"
models:
  changed: {value: 20}
  added: {value: 21}
roles:
  changed: {value: 40}
providers:
  replacement: {value: 70}
"#,
            ),
            &named,
        );
        let config: Example = merged.decode(Reach::Process, |_| Vec::new()).unwrap();
        // The partial layer's defaults do not enter the merge.
        assert_eq!(config.limit, 4);
        assert_eq!(names(&config.models), ["retained", "changed", "added"]);
        let written = |entry: &Named| entry.source.file.clone().unwrap();
        for (entries, expected) in [(&config.models, 20), (&config.roles, 40)] {
            assert_eq!(entries["changed"].value, expected);
            assert!(entries["changed"].note.is_none());
            assert_eq!(&*written(&entries["changed"]), Path::new("workspace"));
            assert_eq!(&*written(&entries["retained"]), Path::new("user"));
        }
        assert_eq!(names(&config.providers), ["replacement"]);
        let replacement = &config.providers["replacement"];
        assert_eq!(&*written(replacement), Path::new("workspace"));
    }

    /// A document within another, by its name, is laid over the one before it a setting
    /// at a time as the outer document is, and the others of its kind are kept.
    #[test]
    fn a_document_within_is_laid_over_one_setting_at_a_time() {
        #[derive(Debug, Default, Decode)]
        #[serde(default)]
        struct Outer {
            within: IndexMap<String, Example>,
        }
        let named = ["models"];
        let mut merged = Merged::default();
        let first = "limit: 2\nmodels:\n  retained: {value: 1}\n  changed: {value: 2}\n";
        merged.overlay_within(&["within", "a"], layer("user", first), &named);
        let second = "models:\n  changed: {value: 20}\n";
        merged.overlay_within(&["within", "a"], layer("workspace", second), &named);
        merged.overlay_within(&["within", "b"], layer("workspace", "limit: 3\n"), &named);
        let outer: Outer = merged.decode(Reach::Process, |_| Vec::new()).unwrap();
        let a = &outer.within["a"];
        assert_eq!(
            (a.limit, names(&a.models)),
            (2, vec!["retained", "changed"])
        );
        assert_eq!(a.models["changed"].value, 20);
        assert_eq!(outer.within["b"].limit, 3);
    }

    /// Each provider is of the layer that wrote it.
    #[test]
    fn a_provider_is_of_the_layer_that_wrote_it() {
        let provider = "{dialect: compatible, codec: chat_completions, \
            base_url: 'http://127.0.0.1:1/v1', models: {m: {model: x, max_context: 4096, max_output: 512}}}";
        let mut merged = Merged::default();
        merged.overlay(
            Written {
                layer: Layer::System,
                ..layer("system", &format!("providers:\n  a: {provider}\n"))
            },
            &skyhook_base::decode::named_keys::<crate::config::Config>(),
        );
        let config: crate::config::Config = merged.decode(Reach::Process, |_| Vec::new()).unwrap();
        assert_eq!(config.providers["a"].layer, Layer::System);
    }
}
