//! What a launch offers a front end: the catalog of its sessions in a kind of place.
use crate::config::mode::Instructions;
use crate::launch::Launch;
use crate::product::Opening;
use skyhook_display::PlaceKind;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::tool::policy::CapabilitySet;
use skyhook_display::{Backend, Catalog, CatalogModel, DraftCatalog, ModeEntry, Offering};
use std::sync::Arc;

/// A draft's catalog: what a new session of `launch` in a place of the kind `place` is
/// offered, every mode it may start in among it, and what it starts with: the launch's
/// configured default, which a form preselects only where the catalog lists it, falling back
/// to the default model or the first model it lists. It lists no model
/// of a provider [signed out](crate::config::Config::signed_out), nor a delegation that
/// runs on one.
pub(crate) async fn draft(launch: &Launch, place: PlaceKind) -> DraftCatalog {
    let runtime = launch.choice.config();
    let program = &launch.product.profile.host;
    let modes = launch
        .start_modes()
        .map(|(name, mode)| (name, mode, launch.new_root(mode)));
    let offered = catalog(launch, place, modes);
    let offered = offered.signing_out(runtime.config().signed_out(program).await);
    let chosen = launch.choice.choice().clone();
    let model = ModelChoice::Model(runtime.default_model().name());
    let first = offered.listed_models().next();
    let first = first.map(|(model, _)| ModelChoice::Model(model.clone()));
    let mut fallen = [Some(chosen.clone()), Some(model), first]
        .into_iter()
        .flatten();
    DraftCatalog {
        preselected: fallen.find(|choice| offered.lists(choice)),
        choice: chosen,
        catalog: Arc::new(offered),
        default_mode: runtime.default_mode().clone(),
        form: (launch.product.factory).form(launch.context(Opening::New(None))),
    }
}

/// What `launch` offers the session it opens in a place of the kind `place`, listing
/// `modes`: a draft's those a new session may start in, an open session's those its root
/// runs in.
pub(crate) fn catalog<'a>(
    launch: &'a Launch,
    place: PlaceKind,
    modes: impl Iterator<Item = (&'a ModeName, &'a Mode<Instructions>, CapabilitySet)>,
) -> Catalog {
    let runtime = launch.choice.config();
    let config = runtime.config();
    let backends = &launch.product.backends;
    let models = runtime.models().map(|(name, profile)| {
        let backend = (backends.disclose(&name.provider))
            .then(|| runtime.endpoint(&name))
            .flatten()
            .map(|(root, codec)| Backend {
                root: root.to_owned(),
                codec,
            });
        let entry = CatalogModel {
            served: profile.model.clone(),
            context: profile.max_context,
            images: profile.supports_images,
            backend,
        };
        (name, entry)
    });
    let modes = modes.map(|(name, mode, root_grants)| {
        let entry = ModeEntry {
            capabilities: mode.capabilities.set().clone(),
            root_grants,
            description: mode.shown().cloned(),
        };
        (name.clone(), entry)
    });
    let mcp = (config.mcp.iter()).map(|(name, server)| (name.clone(), server.catalogued()));
    let own = (runtime.delegations().keys())
        .filter(|name| launch.product.own_delegations.contains(*name))
        .cloned()
        .collect();
    Catalog::new(Offering {
        profile: launch.product.profile.clone(),
        place,
        models: models.collect(),
        delegations: runtime.delegations().clone(),
        modes: modes.collect(),
        approvals: launch.new_approvals(),
        mcp: mcp.collect(),
    })
    .owning(own)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use skyhook_display::config::delegation::ModelChoice;
    use skyhook_display::provider::model::ProviderName;

    use crate::config::Config;
    use crate::display::local::Sessions;
    use crate::display::local::tests::catalog;
    use crate::launch::tests::{hosting, skyhook, startup};
    use crate::provider::dialect::{ConfigHome, LoginFuture, LoginStore, LoginTurn, SavedLogin};

    /// A store that keeps no login, of a host that follows it.
    struct Followed;

    impl LoginStore for Followed {
        fn saved<'a>(
            &'a self,
            _: &'a ProviderName,
        ) -> LoginFuture<'a, Option<(Box<dyn LoginTurn>, SavedLogin)>> {
            Box::pin(async { Ok(None) })
        }

        fn open<'a>(
            &'a self,
            _: &'a ProviderName,
        ) -> LoginFuture<'a, (Box<dyn LoginTurn>, Option<SavedLogin>)> {
            unreachable!("nothing signs in")
        }

        fn peek<'a>(&'a self, _: &'a ProviderName) -> LoginFuture<'a, Option<SavedLogin>> {
            Box::pin(async { Ok(None) })
        }

        fn followed(&self) -> bool {
            true
        }
    }

    /// The draft `yaml` configures, its provider `work` keeping its logins in `home`.
    async fn drafted(yaml: &str, home: ConfigHome) -> skyhook_display::DraftCatalog {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::from_yaml(yaml).unwrap();
        config.providers.get_mut("work").unwrap().home = home;
        let config = config.into_runtime().unwrap();
        let startup = startup(root.path(), &config);
        catalog(&Sessions::own(skyhook(), startup, hosting(root.path()))).await
    }

    const WORK: &str = "  work:\n    dialect: codex\n    models:\n      \
                        m: {model: x, max_context: 4096, max_output: 512}\n";

    /// Where its host follows which providers are signed in, a draft lists no model of one
    /// that signs in and keeps no login, nor a delegation that runs on one, whose children
    /// it does not narrow, and preselects the default model where the default delegation is
    /// not listed, the first model it lists where neither is, and nothing where nothing is;
    /// it still offers every model, and starts on what is named or on its launch's choice
    /// as given. Where its host follows none, as a terminal on its own, it lists every model.
    #[tokio::test]
    async fn a_draft_lists_nothing_of_a_signed_out_provider_its_host_follows() {
        let test = "providers:\n  test:\n    dialect: compatible\n    codec: chat_completions\n    \
                    base_url: http://127.0.0.1:1\n    models:\n      \
                    first: {model: a, max_context: 4096, max_output: 512}\n      \
                    second: {model: b, max_context: 4096, max_output: 512}\n";
        let delegations = "delegations:\n  deep:\n    model: work/m\n    children: \
                           {test/first: Quick}\n  quick:\n    model: test/first\n    \
                           children: {work/m: Deep}\n";
        let defaults = "default_model: test/second\ndefault_delegation: deep\n";
        let yaml = format!("{test}{WORK}{defaults}{delegations}");
        let followed = || ConfigHome::Store(Arc::new(Followed));
        let draft = drafted(&yaml, followed()).await;
        let catalog = &draft.catalog;
        let choice = |name: &str| match name.contains('/') {
            true => ModelChoice::Model(name.parse().unwrap()),
            false => ModelChoice::Delegation(name.parse().unwrap()),
        };
        let every = ["deep", "quick", "test/first", "test/second", "work/m"];
        // What a picker lists, each of which `lists` says it lists, and no other.
        let lists = |catalog: &skyhook_display::Catalog| {
            let delegations = catalog
                .listed_delegations()
                .map(|(name, _)| name.to_string());
            let models = catalog.listed_models().map(|(name, _)| name.to_string());
            let listed = Vec::from_iter(delegations.chain(models));
            let named = |name: &&str| listed.iter().any(|listed| listed == name);
            assert!(
                every
                    .iter()
                    .all(|name| catalog.lists(&choice(name)) == named(name))
            );
            listed
        };
        assert!(every.iter().all(|name| catalog.offers(&choice(name))));
        assert_eq!(lists(catalog), ["quick", "test/first", "test/second"]);
        let quick = catalog.delegation(&"quick".parse().unwrap()).unwrap();
        let children = quick.children.iter();
        let children = Vec::from_iter(children.map(|(model, _)| model.to_string()));
        assert_eq!(children, ["work/m"]);
        assert_eq!(draft.preselected, Some(choice("test/second")));
        let named = choice("work/m");
        assert_eq!(draft.choice_of(Some(&named)), &named);
        assert_eq!(draft.choice_of(None), &choice("deep"));

        let first = test.replace("providers:\n", "");
        let defaults = "default_model: work/m\ndefault_delegation: deep\n";
        let later = format!("providers:\n{WORK}{first}{defaults}{delegations}");
        let after = drafted(&later, followed()).await;
        assert_eq!(after.preselected, Some(choice("test/first")));
        let only = drafted(&format!("providers:\n{WORK}"), followed()).await;
        assert!(!only.catalog.lists(&named) && only.preselected.is_none());
        assert_eq!(only.choice, named);
        let own = drafted(&yaml, ConfigHome::Unfiled).await;
        assert_eq!(lists(&own.catalog), every);
        assert_eq!(own.preselected, Some(choice("deep")));
    }
}
