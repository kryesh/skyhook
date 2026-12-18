//! What a configuration's parts say of each other: target routes, and the host capabilities
//! the running product declares. One run decodes a document and checks these against
//! whatever decoded, so each refusal is reported where it is written, beside every value
//! the decoding refused. The default mode and model are checked when the configuration is
//! sealed, after its product's edits.

use crate::config::mode::Instructions;
use std::collections::BTreeMap;

use skyhook_base::decode::{Context, Decode, Diagnostics, Expected, Node, Path, Segment, Value};

use super::Config;
use crate::mcp::config::McpServerConfig;
use crate::target::Routes;
use skyhook_display::config::mode::Mode;
use skyhook_display::config::mode::ModeName;
use skyhook_display::tool::policy::{HostCapabilityDeclaration, UnknownCapability};

/// A refused setting of a configuration, by its path from the document root.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{path}`: {message}")]
pub struct Refused {
    pub path: Path,
    pub message: String,
    /// The item of the list at `path` that is refused, where the list orders its items
    /// otherwise than written.
    pub item: Option<String>,
    /// What the refused value names, whose own refusal makes this one moot.
    pub about: Option<Vec<Segment>>,
}

impl Refused {
    pub fn new(path: Vec<Segment>, message: impl std::fmt::Display) -> Self {
        Self {
            path: Path(path),
            message: message.to_string(),
            item: None,
            about: None,
        }
    }

    /// Report this refusal at the value it refuses, or the nearest one written.
    pub(crate) fn report(self, root: &Node, cx: &mut Context) {
        let mut path = self.path.0;
        let item = self
            .item
            .as_deref()
            .and_then(|item| match &root.locate(&path).value {
                Value::Seq(items) => items.iter().position(|node| node.as_str() == Some(item)),
                _ => None,
            });
        path.extend(item.map(Segment::Index));
        cx.error_within(root, path, self.message);
    }

    /// The refusal of a name of what `about` holds.
    pub(crate) fn about(self, about: Vec<Segment>) -> Self {
        Self {
            about: Some(about),
            ..self
        }
    }
}

fn key(key: &str) -> Segment {
    Segment::Key(key.to_owned())
}

/// Decode `root` as `T`, then refuse what `check` refuses of whatever decoded, each where
/// it is written. A refusal of a name whose subject was itself refused is left out: the
/// subject's own refusal says why.
pub fn process<T: Decode>(
    root: &Node,
    check: impl FnOnce(&T) -> Vec<Refused>,
) -> Result<T, Diagnostics> {
    process_in(root, Context::default(), check)
}

pub(super) fn process_in<T: Decode>(
    root: &Node,
    mut cx: Context,
    check: impl FnOnce(&T) -> Vec<Refused>,
) -> Result<T, Diagnostics> {
    let value = T::decode(root, &mut cx);
    if let Some(value) = &value {
        let refusals = check(value).into_iter();
        let moot = |refused: &Refused| {
            (refused.about.as_deref()).is_some_and(|about| cx.refused_at(about))
        };
        let refusals: Vec<_> = refusals.filter(|refused| !moot(refused)).collect();
        for refused in refusals {
            refused.report(root, &mut cx);
        }
    }
    cx.finish(value)
}

/// Every capability a mode or an MCP server lists that `declared` does not, refused at the
/// grant.
pub fn undeclared_capabilities<'a>(
    modes: impl IntoIterator<Item = (&'a ModeName, &'a Mode<Instructions>)>,
    mcp: &BTreeMap<String, McpServerConfig>,
    declared: &[HostCapabilityDeclaration],
) -> Vec<Refused> {
    let modes = modes.into_iter().map(|(name, mode)| {
        let capabilities = Vec::from_iter(mode.capabilities.iter());
        ("modes", name.as_str(), capabilities)
    });
    let mcp = (mcp.iter())
        .map(|(name, server)| ("mcp", name.as_str(), Vec::from_iter(server.capabilities())));
    let mut refusals = Vec::new();
    for (section, name, capabilities) in modes.chain(mcp) {
        let path = vec![key(section), key(name), key("capabilities")];
        for error in UnknownCapability::among(capabilities, declared) {
            refusals.push(Refused {
                item: Some(error.name.clone()),
                ..Refused::new(path.clone(), error)
            });
        }
    }
    refusals
}

impl Config {
    /// Everything the configuration's parts refuse of each other, of its targets' routes
    /// those `routes` says, and with `declared`, the host capabilities it grants that the
    /// running product does not declare.
    pub fn refusals(
        &self,
        declared: Option<&[HostCapabilityDeclaration]>,
        routes: Routes,
    ) -> Vec<Refused> {
        let mut refusals = self.targets.refusals(routes);
        if let Some(declared) = declared {
            let undeclared = undeclared_capabilities(&self.modes, &self.mcp, declared);
            refusals.extend(undeclared);
        }
        refusals
    }

    /// What sealing refuses of the configuration's parts, of its targets' routes those
    /// `routes` says, the mode and model new sessions start with among them; else where
    /// the default model is declared, by provider and model.
    pub(crate) fn sealable(&self, routes: Routes) -> Result<Option<(usize, usize)>, Refused> {
        if let Some(refused) = self.refusals(None, routes).into_iter().next() {
            return Err(refused);
        }
        self.defaults()
    }

    /// Where the model new sessions start with is declared, by provider and model, none
    /// where the configuration names none; unless it or the mode they start in names
    /// nothing configured. A product edits both before its launch seals them, so a file
    /// is not refused for them; a host that keeps the configuration a product is
    /// launched from may refuse a change for them.
    pub fn defaults(&self) -> Result<Option<(usize, usize)>, Refused> {
        if let Some(undeclared) = self.undeclared_default() {
            return Err(undeclared);
        }
        let Some(model) = &self.default_model else {
            return Ok(None);
        };
        let selected = self.selected(model).map(|(index, _)| Some(index));
        selected.map_err(|error| {
            let message = format!("{error}, {}", self.configured_models());
            Refused::new(vec![key("default_model")], message)
        })
    }

    /// The mode new sessions start in, where it names none declared.
    pub fn undeclared_default(&self) -> Option<Refused> {
        if self.modes.contains_key(&self.default_mode) {
            return None;
        }
        let message = format!(
            "default_mode is not a declared mode, {}",
            self.declared_modes()
        );
        Some(Refused::new(vec![key("default_mode")], message))
    }

    /// The configured models, as a refused model name lists them.
    pub(crate) fn configured_models(&self) -> Expected<skyhook_display::provider::model::ModelRef> {
        Expected(self.models().map(|(model, _)| model).collect())
    }

    /// The declared modes, as a refused mode name lists them.
    pub(crate) fn declared_modes(&self) -> Expected<skyhook_display::config::mode::ModeName> {
        Expected(self.modes.keys().cloned().collect())
    }
}
