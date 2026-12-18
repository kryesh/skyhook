//! The seed: the `config.yaml` a deployment names, and each hosted product's settings in
//! the file beside it named after the product, imported into the system's layer by the
//! store's first start.

use std::path::{Path, PathBuf};

use skyhook::{
    config::layer::{Merged, Written},
    db::{Db, DbError},
};
use skyhook_base::decode::{Context, Decode, Diagnostics, Node, Segment, Source, Value, json};

use super::{
    Configs,
    document::{Document, MACHINES, Named},
    rows::{self, Name, Row, Rows},
};

#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("{}: {message}", path.display())]
    Unreadable { path: PathBuf, message: String },
    #[error("{} is refused:\n{diagnostics}", path.display())]
    Invalid {
        path: PathBuf,
        diagnostics: Diagnostics,
    },
}

/// The rows a seed writes of each document, with the file each is read from.
#[derive(Default)]
pub(crate) struct Seed(Vec<(Document, Rows, PathBuf)>);

impl Seed {
    /// Write the seed's rows into the system's layer.
    pub(crate) fn put(&self, db: &Db) -> Result<(), DbError> {
        for (document, rows, _) in &self.0 {
            for (row, body) in rows.bodies() {
                rows::put(db, None, document.product(), row, None, body)?;
            }
        }
        Ok(())
    }

    pub(crate) fn imported(&self) {
        for (document, rows, path) in &self.0 {
            tracing::info!(
                seed = %path.display(), %document, rows = rows.keys().len(),
                "imported the seed into the system configuration"
            );
        }
    }
}

impl Configs {
    /// The seed `path` and the settings files beside it, once they decode; none without
    /// a `path`.
    pub(crate) async fn read_seed(&self, path: Option<PathBuf>) -> Result<Seed, SeedError> {
        let Some(path) = path else {
            return Ok(Seed::default());
        };
        let products = self.products.clone();
        let read = move || {
            let mut documents = vec![(Document::of(Named::Config, &products), path.clone())];
            for host in products.hosts() {
                let beside = path.with_file_name(format!("{host}.yaml"));
                let document = Document::of(Named::Product(host.clone()), &products);
                documents.push((document, beside));
            }
            let mut read = Vec::new();
            for (document, path) in documents {
                let document = document.expect("a hosted product's document is hosted");
                let required = document.product().is_none();
                if let Some(rows) = seeded(&document, &path, required)? {
                    read.push((document, rows, path));
                }
            }
            Ok::<_, SeedError>(Seed(read))
        };
        skyhook_base::blocking(read).await
    }
}

/// The rows the file `path` writes of `document`, once they decode as it; none if the
/// file is not there and not `required`.
fn seeded(document: &Document, path: &Path, required: bool) -> Result<Option<Rows>, SeedError> {
    let unreadable = |message: String| SeedError::Unreadable {
        path: path.to_owned(),
        message,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if !required && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(unreadable(error.to_string())),
    };
    let node = skyhook_config::yaml::read(&text, Some(path.into()));
    let node = node.map_err(|error| unreadable(format!("invalid YAML: {error}")))?;
    let kind = node.kind();
    let Value::Map(entries) = node.value else {
        return Err(unreadable(format!(
            "it must be a mapping of settings, not {kind}"
        )));
    };
    let layout = document.layout();
    let mut merged = Merged::default();
    let layer = Written {
        entries: entries.clone(),
        at: node.at,
        layer: skyhook_base::decode::Layer::System,
    };
    merged.overlay(layer, &layout.named);
    let decoded = document.decode(merged, super::document::Judging::Seed);
    decoded.map_err(|diagnostics| SeedError::Invalid {
        path: path.to_owned(),
        diagnostics,
    })?;
    let body = |node: &Node| {
        let text = skyhook_config::yaml::to_string(&json(node));
        text.map_err(|error| unreadable(error.to_string()))
    };
    let (mut cx, mut rows) = (Context::default(), Rows::default());
    for (key, entry) in entries {
        if layout.machined && key == MACHINES {
            // A seed that decoded can only have an empty machines map.
            continue;
        }
        let section = name(&mut cx, &key, &entry.at);
        match (layout.named.contains(&key.as_str()), entry.value.value) {
            (true, Value::Map(named)) => {
                for (written, entry) in named {
                    let within = Segment::Key(key.clone());
                    let name = cx.within(within, |cx| name(cx, &written, &entry.at));
                    if let (Some(section), Some(name)) = (section.clone(), name) {
                        let row = Row::Entry {
                            machine: None,
                            section,
                            name,
                        };
                        rows.put(row, body(&entry.value)?);
                    }
                }
            }
            (_, value) => {
                let value = Node {
                    value,
                    at: entry.value.at,
                };
                if let Some(key) = section {
                    rows.put(Row::Value { machine: None, key }, body(&value)?);
                }
            }
        }
    }
    let rows = cx
        .finish(Some(rows))
        .map_err(|diagnostics| SeedError::Invalid {
            path: path.to_owned(),
            diagnostics,
        })?;
    Ok(Some(rows))
}

/// `key`, written at `at`, as a row's name, or refused where it is written within the
/// mapping that holds it, which a diagnostic names in place of it.
fn name(cx: &mut Context, key: &str, at: &Source) -> Option<Name> {
    let key = Node {
        value: Value::Str(key.to_owned()),
        at: at.clone(),
    };
    Name::decode(&key, cx)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skyhook_display::config::row::InvalidName;

    use super::*;
    use crate::{
        account::tests::caller,
        config::{Layer, tests::PROVIDER},
        tests::server,
    };

    /// A seed that does not decode is refused where it says what is refused. One that
    /// does is the system's layer, each entry and value a row, with the settings beside it of the product it is named after; a central
    /// MCP server among them is offered to every account.
    #[tokio::test]
    async fn a_seed_is_refused_where_it_is_wrong_or_imported_as_rows() {
        let data = tempfile::tempdir().unwrap();
        let server = server(data.path(), "http://skyhook.example", None).await;
        let seed = data.path().join("seed/config.yaml");
        std::fs::create_dir(seed.parent().unwrap()).unwrap();
        let write = |path: &Path, text: &str| std::fs::write(path, text).unwrap();
        let read = async || server.configs.read_seed(Some(seed.clone())).await;
        write(&seed, "max_child_depth: deep\n");
        let refused = read().await.err().unwrap();
        let expected = format!("{}:1:18: `max_child_depth`", seed.display());
        assert!(refused.to_string().contains(&expected), "{refused}");
        // A name the API would refuse is refused where it is written, in place of it.
        write(
            &seed,
            "mcp:\n  \"a\\u202Eb\": {transport: streamable_http, url: 'http://127.0.0.1:1/mcp'}\n",
        );
        let refused = read().await.err().unwrap();
        let expected = format!("{}:2:3: `mcp`: {}", seed.display(), InvalidName);
        assert_eq!(refused.to_string().lines().nth(1), Some(&*expected));
        // No machine can have enrolled on first start.
        write(&seed, "machines:\n  gpu:\n    mcp_defaults: {db: false}\n");
        let refused = read().await.err().unwrap();
        assert!(refused.to_string().contains("`machines.gpu`"), "{refused}");
        let ssh = |name: &str, rest: &str| {
            format!("  {name}: {{host: {name}, transport: {{ssh: {{}}}}, {rest}}}\n")
        };
        let winrm =
            "  w: {host: w, transport: {winrm: {user: u, password: pw, auth: basic, tls: off}}}\n";
        for (targets, refusal) in [
            (ssh("lab", "origin: gpu"), "gpu"),
            (ssh("a", "origin: b") + &ssh("b", "origin: a"), "a cycle at"),
            (
                ssh("j", "via: w") + winrm,
                "`via` must name a target of type `ssh`",
            ),
        ] {
            write(&seed, &format!("targets:\n{targets}"));
            let refused = read().await.err().unwrap();
            assert!(refused.to_string().contains(refusal), "{refused}");
        }

        let provider = PROVIDER.replace('\n', "\n    ");
        write(
            &seed,
            &format!(
                "max_child_depth: 3\nproviders:\n  local:\n    {provider}\ntargets:\n{}\
                 mcp: {{search: {{transport: streamable_http, url: 'http://127.0.0.1:1/mcp'}}}}\n",
                ssh("lab", "")
            ),
        );
        write(
            &seed.with_file_name("tools.yaml"),
            "tools:\n  a: {path: /bin/a}\n",
        );
        let seeded = read().await.unwrap();
        server
            .layers
            .system
            .write(move |db| seeded.put(db))
            .await
            .unwrap();

        let root = caller(&server.accounts, "root").await;
        let read = async |named| {
            let read = server.configs.read(&root, Layer::System, named).await;
            serde_json::to_value(read.unwrap()).unwrap()
        };
        let config = read(Named::Config).await;
        assert_eq!(
            config["values"],
            json!([{"key": "max_child_depth", "value": 3, "revision": "1"}])
        );
        let local = &config["entries"][0];
        assert_eq!(
            (&local["section"], &local["name"]),
            (&json!("providers"), &json!("local"))
        );
        let written = skyhook_config::yaml::from_str(PROVIDER).unwrap();
        assert_eq!(local["value"], written);
        assert_eq!(config["entries"][1]["name"], "lab");
        let tools = read(Named::Product("tools".parse().unwrap())).await;
        let tool =
            json!({"section": "tools", "name": "a", "value": {"path": "/bin/a"}, "revision": "1"});
        assert_eq!(tools["entries"], json!([tool]));
        let access = server.configs.access("search".parse().unwrap()).await;
        let accounts = Vec::new();
        assert_eq!(
            access.unwrap(),
            skyhook_display::config::effective::Access {
                every: true,
                accounts
            }
        );
    }
}
