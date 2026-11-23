//! What a launch offers a front end: the catalog of its sessions in a kind of place.
use crate::config::mode::Instructions;
use crate::launch::Launch;
use crate::product::Opening;
use skyhook_display::PlaceKind;
use skyhook_display::config::mode::{Mode, ModeName};
use skyhook_display::tool::policy::Capability;
use skyhook_display::{Backend, Catalog, CatalogMcp, CatalogModel, DraftCatalog, ModeEntry};
use std::sync::Arc;

/// A draft's catalog: what a new session of `launch` in a place of the kind `place` is
/// offered, every mode it may start in among it, and what it starts with.
pub(crate) fn draft(launch: &Launch, place: PlaceKind) -> DraftCatalog {
    let runtime = launch.model.config();
    DraftCatalog {
        catalog: Arc::new(catalog(launch, place, launch.start_modes())),
        model: launch.model.name(),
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
    modes: impl Iterator<Item = (&'a ModeName, &'a Mode<Instructions>)>,
) -> Catalog {
    let runtime = launch.model.config();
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
    let modes = modes.map(|(name, mode)| {
        let entry = ModeEntry {
            capabilities: mode.capabilities.set().clone(),
            new_root: launch.new_root(mode),
        };
        (name.clone(), entry)
    });
    let mcp = config.mcp.iter().map(|(name, server)| {
        let listed = server.capabilities().iter().cloned();
        let entry = CatalogMcp {
            requires: listed.chain([Capability::Mcp]).collect(),
            default: server.default,
        };
        (name.clone(), entry)
    });
    Catalog {
        profile: launch.product.profile.clone(),
        place,
        models: models.collect(),
        modes: modes.collect(),
        approvals: launch.new_approvals(),
        mcp: mcp.collect(),
    }
}
