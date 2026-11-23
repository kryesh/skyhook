//! The configuration the server keeps: the system's layer, and each account's own layer
//! over it, both in the system store. A layer holds documents, the shared configuration
//! and each hosted product's settings, as rows: an entry of a section of named entries,
//! or a value set whole, each as the text it was written in.
//! The two layers merge by the rule the command line's files merge by, and every change
//! is committed only if what it makes still decodes.

use std::sync::Arc;

use skyhook::{
    config::{Config, layer::Merged},
    db::{Db, DbResult},
    product::Products,
};
use skyhook_base::decode::named_keys;
use skyhook_display::{identity::HostName, provider::model::ProviderName, wire::Changed};

use crate::{
    Error,
    account::{Account, AccountId, Caller, Leave},
    layer::{Layer, Layers},
    link::Links,
    logins::{Defined, Logins},
};

mod document;
mod hidden;
mod rows;
mod seed;

pub(crate) use document::{Diagnostic, Misplaced, Named, Shared};
pub(crate) use hidden::Hidden;
pub(crate) use rows::{Listed, Name, Row};
pub use seed::SeedError;

use document::{Document, Faults, Judging, Writing, admit, configuration};
use rows::Rows;

#[derive(Clone, Debug)]
pub(crate) enum Change {
    /// Give the row this text, in its place if it has one.
    Put(String),
    Delete,
}

/// The configuration of both layers, and the products whose settings they hold; a
/// change to a provider entry ends the entry's sign-in, which `logins` holds. A target
/// routes only through the machines that are targets now, as `links` says.
pub(crate) struct Configs {
    layers: Arc<Layers>,
    products: Arc<Products>,
    logins: Arc<Logins>,
    links: Arc<Links>,
}

impl Configs {
    pub(crate) fn new(
        layers: Arc<Layers>,
        products: Products,
        logins: Arc<Logins>,
        links: Arc<Links>,
    ) -> Self {
        Self {
            layers,
            products: Arc::new(products),
            logins,
            links,
        }
    }

    /// The rows `caller` reads of `layer`'s document `named`, as they were written, each
    /// target that cannot be used now with why. Only an admin reads the system's, which may
    /// hold credentials.
    pub(crate) async fn read(
        &self,
        caller: &Caller,
        layer: Layer,
        named: Named,
    ) -> Result<Listed, Error> {
        caller.leave_in(layer)?;
        let document = Document::of(named, &self.products)?;
        let owner = caller.account.id.owning(layer);
        let online = self.links.online.peers();
        let read = move |db: &Db| {
            let rows = Rows::read(db, owner, document.product())?;
            let faults = match document {
                Document::Config(_) => Some(Faults::read(db, owner, &rows, &online)?),
                Document::Settings(..) => None,
            };
            let fault = |row: &Row| faults.as_ref()?.fault(row);
            Ok::<_, Error>(rows.listed(fault))
        };
        self.layers.system.read(read).await
    }

    /// Make `change` to `row` of `layer`'s document `named`, as `leave`'s caller asks,
    /// unless what it makes does not decode, over the system's rows as the same turn
    /// reads them. A provider entry's sign-in ends with the turn that changes the entry.
    pub(crate) async fn change(
        &self,
        leave: Leave,
        layer: Layer,
        named: Named,
        row: Row,
        change: Change,
    ) -> Result<(), Error> {
        let document = Document::of(named, &self.products)?;
        let row = document.place(layer, row)?;
        let provider = match (document.product(), &row) {
            (None, Row::Entry { section, name }) if section.as_str() == "providers" => {
                name.as_str().parse::<ProviderName>().ok()
            }
            _ => None,
        };
        let logins = self.logins.clone();
        let target = document.target(&row, &change).cloned();
        let target = target.map(|target| (target, self.links.online.peers()));
        let write = move |account: &Account, db: &Db| {
            let id = account.id;
            let (product, owner) = (document.product(), id.owning(layer));
            let user = owner.map(|owner| Rows::read(db, Some(owner), product));
            let routed = match &target {
                Some((target, online)) => {
                    let machines = crate::link::machine_targets(db, owner, online)?;
                    Some((target.as_str(), machines))
                }
                None => None,
            };
            let writing = routed
                .as_ref()
                .map(|(target, machines)| Writing { target, machines });
            let made = made(
                &document,
                (Rows::read(db, None, product)?, user.transpose()?),
                &row,
                &change,
                writing,
            )
            .and_then(|()| apply(db, owner, product, &row, &change));
            if let (Ok(()), Some(provider)) = (&made, &provider) {
                logins.forget_entry(layer, account.id, provider);
            }
            let (account, change) = (account.name.as_str(), change.name());
            match &made {
                Ok(()) => tracing::info!(
                    account, %layer, %document, %row, change, "changed the configuration"
                ),
                Err(Error::Refused(refused)) => {
                    let paths = Vec::from_iter(refused.iter().map(|refused| &refused.path[..]));
                    let refused = paths.join(", ");
                    tracing::info!(
                        account, %layer, %document, %row, change, refused,
                        "refused a configuration change, for what it would make"
                    );
                }
                Err(_) => {}
            }
            made.map(|()| id)
        };
        let account = self.layers.turn(leave, write).await?;
        // The system's layer is beneath every account's.
        let changed = Changed::Configuration;
        match layer {
            Layer::System => self.links.notices.tell_every(changed),
            Layer::User => self.links.notices.tell([account], changed),
        }
        Ok(())
    }
}

/// What an account launches a product with: the shared configuration, with the account's
/// choice of its MCP servers, and the product's settings, the system's rows overlaid by
/// the account's; and those rows, which say what
/// the account reads of them by name alone. All of it is of one state of both layers.
pub(crate) struct Effective {
    pub(crate) shared: Shared,
    pub(crate) settings: Merged,
    pub(crate) hidden: Hidden,
}

impl Configs {
    pub(crate) fn products(&self) -> &Arc<Products> {
        &self.products
    }

    /// What `account` launches `product` with, unless its layer over the system's does
    /// not decode, or the product is not hosted.
    pub(crate) async fn effective(
        &self,
        account: AccountId,
        product: &HostName,
    ) -> Result<Effective, Error> {
        let hosted = self.products.get(product)?.clone();
        let product = product.clone();
        let read = move |db: &Db| {
            let shared = both(db, account, None)?;
            Ok::<_, Error>([shared, both(db, account, Some(&product))?])
        };
        let [(system, user), (system_settings, user_settings)] =
            self.layers.system.read(read).await?;
        let admitted = |merged: Merged| hosted.admit(&merged).map(|()| merged);
        let settings = admit(
            &hosted.named(),
            &system_settings,
            Some(&user_settings),
            admitted,
        );
        Ok(Effective {
            shared: self.shared(&system, Some(&user))?,
            settings: settings.map_err(Error::Refused)?,
            hidden: Hidden([(system, user), (system_settings, user_settings)]),
        })
    }

    fn shared(&self, system: &Rows, user: Option<&Rows>) -> Result<Shared, Error> {
        let declared = self.products.capabilities();
        let decode = |merged| configuration(&declared, merged);
        admit(&named_keys::<Config>(), system, user, decode).map_err(Error::Refused)
    }

    /// The entry `provider` in the shared configuration `layer` makes for `account`, the
    /// system's alone or the account's over it, with the layer that defines it and its
    /// text there; none where no layer defines it; unless what the layers make does not
    /// decode.
    pub(crate) async fn provider(
        &self,
        account: AccountId,
        layer: Layer,
        provider: &ProviderName,
    ) -> Result<Option<Defined>, Error> {
        let read = move |db: &Db| {
            let user = account
                .owning(layer)
                .map(|owner| Rows::read(db, Some(owner), None));
            Ok::<_, Error>((Rows::read(db, None, None)?, user.transpose()?))
        };
        let (mut system, mut user) = self.layers.system.read(read).await?;
        let config = self.shared(&system, user.as_ref())?.config;
        let Some(entry) = config.providers.get(provider) else {
            return Ok(None);
        };
        let layer = entry.layer;
        let (Ok(section), Ok(name)) = ("providers".parse(), provider.as_str().parse()) else {
            return Ok(None);
        };
        let rows = match layer {
            Layer::System => Some(&mut system),
            Layer::User => user.as_mut(),
        };
        let revision = rows.and_then(|rows| rows.take(&Row::Entry { section, name }));
        Ok(revision.map(|revision| Defined {
            account,
            layer,
            provider: provider.clone(),
            revision,
            config,
        }))
    }
}

fn both(db: &Db, account: AccountId, product: Option<&HostName>) -> DbResult<(Rows, Rows)> {
    let user = Rows::read(db, Some(account), product)?;
    Ok((Rows::read(db, None, product)?, user))
}

impl Change {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Delete => "delete",
        }
    }
}

/// Check that `change` to `row` of the changed layer's rows, the user's when `user`
/// holds them and else the system's, makes a document that decodes, and that the target
/// `writing` says it writes routes through nothing but the layers' targets and the
/// machines its writer may name.
fn made(
    document: &Document,
    (mut system, mut user): (Rows, Option<Rows>),
    row: &Row,
    change: &Change,
    writing: Option<Writing<'_>>,
) -> Result<(), Error> {
    let changed = user.as_mut().unwrap_or(&mut system);
    match change {
        Change::Put(body) => changed.put(row.clone(), body.clone()),
        Change::Delete if changed.remove(row) => {}
        Change::Delete => return Err(Error::NoEntry),
    }
    document
        .admit(&system, user.as_ref(), Judging::Change(writing))
        .map_err(Error::Refused)
}

fn apply(
    db: &Db,
    owner: Option<AccountId>,
    product: Option<&HostName>,
    row: &Row,
    change: &Change,
) -> Result<(), Error> {
    match change {
        Change::Put(body) => rows::put(db, owner, product, row, body)?,
        Change::Delete => rows::remove(db, owner, product, row)?,
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use skyhook::{
        config::Refused,
        product::{Configured, Product, SessionContext, Settings, Skyhook},
    };
    use skyhook_base::decode::{Decode, Segment};
    use skyhook_chat::Chat;
    use skyhook_display::{
        identity::SessionId,
        product::{
            Profile, RootMode, Rooting,
            page::{Block, Cell, Disclosed, Fact, Page},
        },
    };

    use super::*;
    use crate::{
        Server,
        account::{
            Role,
            tests::{account, caller},
        },
        sessions::tests::{Hosted, owned, system},
        tests::server,
    };

    /// A fixture product whose settings name tools, at most `limit` of them, which warns
    /// where they name none, and MCP servers it adds, fixes its root's mode, and whose
    /// page of its sessions names each.
    pub(crate) struct Tools;

    #[derive(Debug, Default, Decode)]
    #[serde(default)]
    pub(crate) struct ToolSettings {
        tools: BTreeMap<String, Tool>,
        limit: Option<usize>,
        mcp: BTreeMap<String, skyhook::mcp::McpServerConfig>,
    }

    #[derive(Debug, Decode)]
    struct Tool {
        #[expect(dead_code, reason = "a tool's settings are only decoded")]
        path: String,
    }

    impl Settings for ToolSettings {
        fn check(&self) -> Vec<Refused> {
            let exceeded = self.limit.is_some_and(|limit| self.tools.len() > limit);
            let limit = vec![Segment::Key("limit".into())];
            Vec::from_iter(exceeded.then(|| Refused::new(limit, "more tools than the limit")))
        }
    }

    /// What [`Tools`] warns of settings that name no tool.
    pub(crate) const UNNAMED: &str = "no tools are named";

    impl Product for Tools {
        type Settings = ToolSettings;
        type Launch = ();

        fn profile(&self) -> Profile {
            Profile {
                host: "tools".parse().unwrap(),
                display_name: "Tools".into(),
                root_mode: RootMode::Fixed,
                rooting: Rooting::Workspace,
                capabilities: Vec::new(),
                required: skyhook_display::tool::policy::Requires::none(),
            }
        }

        async fn configure(
            &self,
            config: &mut Config,
            settings: ToolSettings,
            (): (),
            _: SessionContext<'_>,
        ) -> Result<Configured, skyhook::product::Error> {
            config.mcp.extend(settings.mcp);
            let unnamed = settings.tools.is_empty().then(|| UNNAMED.to_owned());
            Ok(Configured {
                warnings: Vec::from_iter(unnamed),
                ..Configured::default()
            })
        }

        async fn survey(
            &self,
            _: &std::path::Path,
            ids: Vec<SessionId>,
            _: Disclosed,
        ) -> Result<Page, skyhook::product::Error> {
            let named = ids.into_iter().map(|id| Fact {
                label: "session".to_owned(),
                value: Cell::from(id.to_string()),
            });
            Ok(Page {
                blocks: vec![Block::Facts(named.collect())],
            })
        }
    }

    /// The products a test server hosts: the plain one, [`Tools`] and the chat product.
    pub(crate) fn products() -> Products {
        let products = Products::default().with(Skyhook).unwrap();
        products.with(Tools).unwrap().with(Chat).unwrap()
    }

    /// A provider entry, six lines long.
    pub(crate) const PROVIDER: &str = "dialect: compatible\ncodec: chat_completions\n\
        base_url: http://127.0.0.1:1/v1\nmodels:\n  m: {model: x, max_context: 4096, max_output: 512}\n";

    pub(crate) fn entry(section: &str, name: &str) -> Row {
        Row::Entry {
            section: section.parse().unwrap(),
            name: name.parse().unwrap(),
        }
    }

    /// A server with the admin `root` and the user `alice`, and the leave of each.
    async fn fixture() -> (tempfile::TempDir, Server, Leave, Leave) {
        let data = tempfile::tempdir().unwrap();
        let server = server(data.path(), "http://skyhook.example", None).await;
        let root = caller(&server.accounts, "root").await.admin().unwrap();
        let alice = caller(&server.accounts, "alice").await.leave();
        (data, server, root, alice)
    }

    /// Make `change` to `row` of `layer`'s shared configuration.
    async fn change(
        server: &Server,
        leave: Leave,
        layer: Layer,
        row: Row,
        change: Change,
    ) -> Result<(), Error> {
        let changed = server
            .configs
            .change(leave, layer, Named::Config, row, change);
        changed.await
    }

    /// Put `body` at `row` of `layer`'s shared configuration.
    async fn put(
        server: &Server,
        leave: Leave,
        layer: Layer,
        row: Row,
        body: &str,
    ) -> Result<(), Error> {
        change(server, leave, layer, row, Change::Put(body.into())).await
    }

    type Refusal = (Layer, Option<Row>, u64, u64, String);

    /// What is refused of a change, each as its layer, row, line and column, and path.
    fn refused(changed: Result<(), Error>) -> Vec<Refusal> {
        let Err(Error::Refused(refused)) = changed else {
            panic!("the change was not refused: {changed:?}");
        };
        let refused = refused.into_iter();
        refused
            .map(|refused| {
                let Diagnostic {
                    layer,
                    row,
                    line,
                    column,
                    path,
                    ..
                } = refused;
                (layer, row, line, column, path)
            })
            .collect()
    }

    /// A user's credential is the value itself, which the system's need not be: any other
    /// source is refused in the user's entry, where it is written.
    #[tokio::test]
    async fn a_users_credential_is_refused_unless_it_is_written_literally() {
        let (_data, server, root, alice) = fixture().await;
        let keyed = format!("{PROVIDER}api_key: {{env: KEY}}\n");
        let shared = put(
            &server,
            root,
            Layer::System,
            entry("providers", "shared"),
            &keyed,
        );
        shared.await.unwrap();
        let own = put(
            &server,
            alice,
            Layer::User,
            entry("providers", "own"),
            &keyed,
        );
        let path = "providers.own.api_key.env".to_owned();
        let row = Some(entry("providers", "own"));
        assert_eq!(refused(own.await), [(Layer::User, row, 6, 16, path)]);
        let literal = format!("{PROVIDER}api_key: sk-written\n");
        let own = put(
            &server,
            alice,
            Layer::User,
            entry("providers", "own"),
            &literal,
        );
        own.await.unwrap();
    }

    /// A change is refused, and nothing changed, when what it makes would not decode:
    /// by itself, or over the system's layer, each refusal in the entry that writes it,
    /// where it does. A user's entry may name what the system's layer defines.
    #[tokio::test]
    async fn a_change_whose_merged_configuration_does_not_decode_changes_nothing() {
        let (_data, server, root, alice) = fixture().await;
        let target = "host: box\ntransport: {ssh: {}}\nvia: jump\n";
        let routed = put(&server, alice, Layer::User, entry("targets", "box"), target);
        let row = Some(entry("targets", "box"));
        let refusal = (Layer::User, row, 3, 6, "targets.box.via".to_owned());
        assert_eq!(refused(routed.await), [refusal]);
        let codec = PROVIDER.replace("chat_completions", "chat");
        let unknown = put(
            &server,
            alice,
            Layer::User,
            entry("providers", "own"),
            &codec,
        );
        let row = Some(entry("providers", "own"));
        let refusal = (Layer::User, row, 2, 8, "providers.own.codec".to_owned());
        assert_eq!(refused(unknown.await), [refusal]);
        let holder = caller(&server.accounts, "alice").await;
        let read = server.configs.read(&holder, Layer::User, Named::Config);
        let listed = serde_json::to_value(read.await.unwrap()).unwrap();
        assert_eq!(listed, serde_json::json!({"entries": [], "values": []}));

        let jump = "host: jump\ntransport: {ssh: {}}\n";
        let defined = put(&server, root, Layer::System, entry("targets", "jump"), jump);
        defined.await.unwrap();
        let routed = put(&server, alice, Layer::User, entry("targets", "box"), target);
        routed.await.unwrap();
        // The system's layer is checked alone: what an account lays over it is the
        // account's to mend.
        let removed = change(
            &server,
            root,
            Layer::System,
            entry("targets", "jump"),
            Change::Delete,
        );
        removed.await.unwrap();
    }

    /// A target is written routed through the layers' own targets and the machines its
    /// writer may name then: in an account's layer those the account may use, and in the
    /// system's the system's machines. Any other name is refused where it is written.
    #[tokio::test]
    async fn a_target_is_written_routed_only_through_targets_and_machines_its_writer_may_name() {
        let hosted = Hosted::start().await;
        account(&hosted.app.accounts, "bob", Role::User).await;
        let _gpu = system(&hosted, "gpu", &["alice"]).await;
        let _bobs = owned(&hosted, "bob", "bobs").await;
        let _mine = owned(&hosted, "alice", "mine").await;
        let root = caller(&hosted.app.accounts, "root").await.admin().unwrap();
        let alice = caller(&hosted.app.accounts, "alice").await.leave();
        let written = async |leave, layer, edge: &str, named: &str| {
            let target = format!("host: lab\ntransport: {{ssh: {{}}}}\n{edge}: {named}\n");
            let row = entry("targets", "lab-db");
            match put(&hosted.app, leave, layer, row, &target).await {
                Ok(()) => None,
                Err(Error::Refused(refused)) => Some(refused[0].to_string()),
                Err(error) => panic!("{error}"),
            }
        };
        for (leave, layer, origin) in [
            (alice, Layer::User, "gpu"),
            (alice, Layer::User, "mine"),
            (root, Layer::System, "gpu"),
        ] {
            let written = written(leave, layer, "origin", origin).await;
            assert_eq!(written, None, "{origin}");
        }
        for (leave, layer, origin) in [
            (alice, Layer::User, "bobs"),
            (root, Layer::System, "mine"),
            (alice, Layer::User, "buld-1"),
        ] {
            let refused = written(leave, layer, "origin", origin).await.unwrap();
            let named = format!("`targets.lab-db.origin`: no target or machine named `{origin}`");
            assert!(refused.ends_with(&named), "{refused}");
        }
        // A machine is no jump.
        let unjumpable = "`targets.lab-db.via`: target `lab-db`: `via` must name a target of \
                          type `ssh`; `gpu` is `daemon`";
        for (leave, layer) in [(alice, Layer::User), (root, Layer::System)] {
            let jumping = written(leave, layer, "via", "gpu").await.unwrap();
            assert!(jumping.ends_with(unjumpable), "{jumping}");
        }
        let looped = written(root, Layer::System, "via", "lab-db").await.unwrap();
        assert!(looped.ends_with("a cycle at `lab-db`"), "{looped}");
    }

    /// A change that leaves new sessions no mode or model to start with is refused where
    /// it is written, with what a launch would say: a value naming nothing, in either
    /// layer, and an account's entry that takes away what the system's value names.
    #[tokio::test]
    async fn a_change_leaving_no_default_mode_or_model_is_refused_where_it_is_written() {
        let (_data, server, root, alice) = fixture().await;
        let value = |key: &str| Row::Value {
            key: key.parse().unwrap(),
        };
        let put = |leave, layer, row, body: &str| {
            let change = Change::Put(body.into());
            server
                .configs
                .change(leave, layer, Named::Config, row, change)
        };
        let shared = put(root, Layer::System, entry("providers", "shared"), PROVIDER);
        shared.await.unwrap();
        // The one refusal of a change, at the start of `layer`'s value `key`.
        let refused = |changed: Result<(), Error>, layer, key: &str| {
            let Err(Error::Refused(refused)) = changed else {
                panic!("the change was not refused: {changed:?}");
            };
            let [
                Diagnostic {
                    layer: at,
                    row,
                    line: 1,
                    column: 1,
                    message,
                    ..
                },
            ] = &refused[..]
            else {
                panic!("{refused:?}");
            };
            assert_eq!((*at, row), (layer, &Some(value(key))));
            message.clone()
        };
        let unknown = "model is not configured, expected one of `shared/m`";
        let named = put(root, Layer::System, value("default_model"), "shared/none");
        assert_eq!(
            refused(named.await, Layer::System, "default_model"),
            unknown
        );
        let own = put(alice, Layer::User, value("default_model"), "shared/n");
        assert_eq!(refused(own.await, Layer::User, "default_model"), unknown);
        let mode = put(root, Layer::System, value("default_mode"), "missing");
        let undeclared = "default_mode is not a declared mode, expected one of `general`";
        assert_eq!(
            refused(mode.await, Layer::System, "default_mode"),
            undeclared
        );

        let named = put(root, Layer::System, value("default_model"), "shared/m");
        named.await.unwrap();
        let other = PROVIDER.replace("  m:", "  n:");
        let replaced = put(alice, Layer::User, entry("providers", "shared"), &other);
        let unknown = "model is not configured, expected one of `shared/n`";
        assert_eq!(
            refused(replaced.await, Layer::System, "default_model"),
            unknown
        );
    }

    /// An account may redefine a target the system's are routed through as any target of
    /// its own may be, though the system's route through it would then fail: the system's
    /// leaves that account's sessions, and the account's layer is never refused for it,
    /// whether the account's redefinition or the system's target comes first.
    #[tokio::test]
    async fn an_accounts_redefinition_of_a_system_jump_is_refused_for_no_system_target() {
        let winrm = "host: b\ntransport: {winrm: {user: u, password: pw, auth: basic, tls: off}}\n";
        let via = "host: p\ntransport: {ssh: {}}\nvia: bastion\n";
        for (prod, bastion) in [
            (via, "host: b2\ntransport: {ssh: {}}\n"),
            (via, winrm),
            (
                "host: p\ntransport: {ssh: {password: sys}}\nvia: bastion\n",
                "host: b\ntransport: {ssh: {password: mine}}\n",
            ),
            (via, "host: b\ntransport: {ssh: {}}\norigin: other\n"),
        ] {
            let (_data, server, root, alice) = fixture().await;
            let system =
                |name, body| put(&server, root, Layer::System, entry("targets", name), body);
            let own = || {
                put(
                    &server,
                    alice,
                    Layer::User,
                    entry("targets", "bastion"),
                    bastion,
                )
            };
            let id = caller(&server.accounts, "alice").await.account.id;
            let product = "skyhook".parse().unwrap();
            system("bastion", "host: b\ntransport: {ssh: {}}\n")
                .await
                .unwrap();
            system("other", "host: o\ntransport: {ssh: {}}\n")
                .await
                .unwrap();
            own().await.unwrap();
            system("prod", prod).await.unwrap();
            server.configs.effective(id, &product).await.unwrap();
            let row = entry("targets", "bastion");
            change(&server, alice, Layer::User, row, Change::Delete)
                .await
                .unwrap();
            own().await.unwrap();
            server.configs.effective(id, &product).await.unwrap();
        }
    }

    /// A product's settings are its own document, decoded and checked by the product; a
    /// document of a product that is not hosted is refused, naming what is.
    #[tokio::test]
    async fn a_products_settings_are_checked_by_it_and_an_unhosted_products_refused() {
        let (_data, server, root, _) = fixture().await;
        let tools = || Named::Product("tools".parse().unwrap());
        let put = |row, body: &str| {
            let change = Change::Put(body.into());
            server
                .configs
                .change(root, Layer::System, tools(), row, change)
        };
        put(entry("tools", "a"), "path: /bin/a").await.unwrap();
        put(entry("tools", "b"), "path: /bin/b").await.unwrap();
        let limit = || Row::Value {
            key: "limit".parse().unwrap(),
        };
        let refusal = (Layer::System, Some(limit()), 1, 1, "limit".to_owned());
        assert_eq!(refused(put(limit(), "1").await), [refusal]);
        let misplaced = put(entry("limit", "x"), "1").await;
        assert!(
            matches!(misplaced, Err(Error::Misplaced(_))),
            "{misplaced:?}"
        );

        let other = Named::Product("other".parse().unwrap());
        let change = Change::Put("1".into());
        let unhosted = server
            .configs
            .change(root, Layer::System, other, limit(), change);
        let Err(Error::Unhosted(unhosted)) = unhosted.await else {
            panic!("an unhosted product's settings were changed");
        };
        let hosted = "`other` is not hosted here; the products hosted are `skyhook`, `tools`, \
                      `skyhook-chat`";
        assert_eq!(unhosted.to_string(), hosted);
    }

    /// Settings their product says only the system's layer writes are refused in an
    /// account's layer, and kept in the system's.
    #[tokio::test]
    async fn settings_only_the_system_writes_are_refused_in_an_accounts_layer() {
        let (_data, server, root, alice) = fixture().await;
        let put = |leave, layer| {
            let chat = Named::Product("skyhook-chat".parse().unwrap());
            let instructions = Row::Value {
                key: "instructions".parse().unwrap(),
            };
            let change = Change::Put("Answer briefly.".into());
            server
                .configs
                .change(leave, layer, chat, instructions, change)
        };
        let refused = put(alice, Layer::User).await;
        assert!(
            matches!(refused, Err(Error::Misplaced(Misplaced::Layer(_)))),
            "{refused:?}"
        );
        put(root, Layer::System).await.unwrap();
    }
}
