//! Products a host serves side by side: each held without its type, behind the host name
//! that tags its sessions, and the registry of them a host is built with.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use indexmap::IndexMap;
use skyhook_base::decode::{Decode, Diagnostics, Layer, Reach, Shape, named_keys, one_of};

use super::{HookFuture, Product, Settings};
use crate::{
    config::{Config, layer::Merged},
    launch::{ConfiguredHost, LaunchError, request::ExecutionRequest},
    session::Schema,
};
use skyhook_display::config::effective::{Delegated, Shared};
use skyhook_display::config::row::Row;
use skyhook_display::identity::{HostName, SessionId};
use skyhook_display::product::Profile;
use skyhook_display::product::page::{Disclosed, Page};
use skyhook_display::tool::policy::HostCapabilityDeclaration;

pub type Configuring<'a> =
    Pin<Box<dyn Future<Output = Result<ConfiguredHost, LaunchError>> + Send + 'a>>;

pub struct Launching<'a> {
    pub config: Config,
    /// The product's settings, as the host layers them, decoded consulting nothing
    /// beyond what they write.
    pub settings: &'a Merged,
    pub sessions: PathBuf,
    pub request: &'a ExecutionRequest,
}

pub trait Hosted: Send + Sync + 'static {
    fn profile(&self) -> Profile;

    fn schema(&self) -> Schema;

    /// The top-level keys of the product's settings whose entries layer by name.
    fn named(&self) -> Vec<&'static str>;

    fn writer(&self) -> Layer;

    /// What a document of the product's settings may write, its user's values consulting
    /// what `reach` allows.
    fn describe(&self, reach: Reach) -> Shape;

    /// Whether `settings` decode as the product's settings, consulting nothing beyond
    /// what they write, with nothing their parts refuse of each other; else every
    /// refusal, where it is written.
    fn admit(&self, settings: &Merged) -> Result<(), Diagnostics>;

    /// What an account reads of `row`, the system's entry `settings` hold alone, as
    /// [`Settings::shared`] says; by its name alone where it does not decode by itself.
    fn shared(&self, settings: &Merged, row: &Row) -> Shared;

    /// The delegation `settings` make for sessions launched from `config`, as
    /// [`Settings::delegation`] says; none where they do not decode.
    fn delegation(&self, settings: &Merged, config: &Config) -> Option<Delegated>;

    /// Configure the product for one launch, as [`configure`](crate::launch::configure)
    /// does a product of a known type, with what a launch chooses left at its default.
    fn configure<'a>(&'a self, launching: Launching<'a>) -> Configuring<'a>;

    /// [`Product::survey`].
    fn survey<'a>(
        &'a self,
        sessions: &'a Path,
        ids: Vec<SessionId>,
        open: Disclosed,
    ) -> HookFuture<'a, Page>;

    /// [`Product::inspect`].
    fn inspect<'a>(
        &'a self,
        view: usize,
        sessions: &'a Path,
        session: SessionId,
        open: Disclosed,
    ) -> HookFuture<'a, Page>;
}

impl<P: Product> Hosted for P
where
    P::Launch: Default,
{
    fn profile(&self) -> Profile {
        Product::profile(self)
    }

    fn schema(&self) -> Schema {
        super::schema(self)
    }

    fn named(&self) -> Vec<&'static str> {
        named_keys::<P::Settings>()
    }

    fn writer(&self) -> Layer {
        P::Settings::WRITER
    }

    fn describe(&self, reach: Reach) -> Shape {
        P::Settings::describe(reach)
    }

    fn admit(&self, settings: &Merged) -> Result<(), Diagnostics> {
        settings
            .decode(Reach::Document, P::Settings::check)
            .map(drop)
    }

    fn shared(&self, settings: &Merged, row: &Row) -> Shared {
        let decoded = settings.decode(Reach::Document, |_: &P::Settings| Vec::new());
        decoded.map_or(Shared::Named, |settings| settings.shared(row))
    }

    fn delegation(&self, settings: &Merged, config: &Config) -> Option<Delegated> {
        let decoded = settings.decode(Reach::Document, |_: &P::Settings| Vec::new());
        decoded.ok()?.delegation(config)
    }

    fn configure<'a>(&'a self, launching: Launching<'a>) -> Configuring<'a> {
        let Launching {
            config,
            settings,
            sessions,
            request,
        } = launching;
        Box::pin(async move {
            let settings = settings.decode(Reach::Document, P::Settings::check);
            let settings = settings.map_err(|refused| LaunchError::Product(refused.into()))?;
            let launch = P::Launch::default();
            crate::launch::configure(self, settings, launch, config, sessions, request).await
        })
    }

    fn survey<'a>(
        &'a self,
        sessions: &'a Path,
        ids: Vec<SessionId>,
        open: Disclosed,
    ) -> HookFuture<'a, Page> {
        Box::pin(Product::survey(self, sessions, ids, open))
    }

    fn inspect<'a>(
        &'a self,
        view: usize,
        sessions: &'a Path,
        session: SessionId,
        open: Disclosed,
    ) -> HookFuture<'a, Page> {
        Box::pin(Product::inspect(self, view, sessions, session, open))
    }
}

/// The products a host serves, by host name, in the order it was given them.
#[derive(Default)]
pub struct Products(IndexMap<HostName, Arc<dyn Hosted>>);

#[derive(Debug, thiserror::Error)]
#[error("two products are named `{0}`")]
pub struct Duplicate(pub HostName);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{product}` is not hosted here; the products hosted are {}", one_of(.hosted))]
pub struct Unhosted {
    pub product: HostName,
    pub hosted: Vec<HostName>,
}

impl Products {
    pub fn with<P: Product>(mut self, product: P) -> Result<Self, Duplicate>
    where
        P::Launch: Default,
    {
        let host = Product::profile(&product).host;
        if self.0.contains_key(&host) {
            return Err(Duplicate(host));
        }
        self.0.insert(host, Arc::new(product));
        Ok(self)
    }

    pub fn get(&self, host: &HostName) -> Result<&Arc<dyn Hosted>, Unhosted> {
        self.0.get(host).ok_or_else(|| Unhosted {
            product: host.clone(),
            hosted: self.0.keys().cloned().collect(),
        })
    }

    /// The hosted products' names, in the order the host was given them.
    pub fn hosts(&self) -> impl Iterator<Item = &HostName> {
        self.0.keys()
    }

    /// Every host capability a hosted product declares, once by name.
    pub fn capabilities(&self) -> Vec<HostCapabilityDeclaration> {
        let mut declared: Vec<HostCapabilityDeclaration> = Vec::new();
        let every = self
            .0
            .values()
            .flat_map(|product| product.profile().capabilities);
        for declaration in every {
            if !declared.iter().any(|held| held.name == declaration.name) {
                declared.push(declaration);
            }
        }
        declared
    }

    /// Every host capability a hosted product declares, once by name, as a description
    /// offers it: by its title, beside the name of the first product declaring it.
    pub fn offered(&self) -> Vec<skyhook_base::decode::Named> {
        let mut offered: Vec<skyhook_base::decode::Named> = Vec::new();
        for product in self.0.values() {
            let profile = product.profile();
            for declared in &profile.capabilities {
                if !offered
                    .iter()
                    .any(|held| held.name == declared.name.as_str())
                {
                    offered.push(declared.offered(&profile.display_name));
                }
            }
        }
        offered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::layer::Written;
    use skyhook_base::decode::{Decode, Value};
    use skyhook_worker::secret::Credential;

    #[derive(Debug, Default, Decode)]
    #[expect(dead_code, reason = "the settings are only decoded")]
    struct Keyed {
        key: Option<Credential>,
    }

    impl Settings for Keyed {}

    struct KeyedProduct;

    impl Product for KeyedProduct {
        type Settings = Keyed;
        type Launch = ();

        fn profile(&self) -> Profile {
            Product::profile(&crate::product::Skyhook)
        }
    }

    /// A product's settings an account writes hold a credential as its value alone: one
    /// naming its source is refused there, where the system's may name one.
    #[test]
    fn a_products_settings_hold_an_accounts_credentials_literally() {
        let admitted = |layer, key: &str| {
            let node = skyhook_config::yaml::read(&format!("key: {key}\n"), None).unwrap();
            let Value::Map(entries) = node.value else {
                panic!("settings are a mapping");
            };
            let mut merged = Merged::default();
            merged.overlay(
                Written {
                    entries,
                    at: node.at,
                    layer,
                },
                &[],
            );
            KeyedProduct.admit(&merged)
        };
        assert!(admitted(Layer::User, "{env: HOME}").is_err());
        admitted(Layer::System, "{env: HOME}").unwrap();
        admitted(Layer::User, "literal").unwrap();
    }
}
