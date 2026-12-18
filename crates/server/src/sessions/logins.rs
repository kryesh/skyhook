//! A display connection's provider sign-ins: of the entry of a layer that defines the
//! provider, which the server's [logins](crate::logins) run and keep.

use skyhook_display::{Refusal, provider::model::ProviderName};

use super::{Front, Holder};
use crate::{
    Error,
    account::{Asker, Caller, Role},
    layer::Layer,
    logins::Defined,
};

impl Front {
    /// `layer`'s entry `provider` for the connection's account, and who asks of it, by
    /// the account's role as it is now. A signed-in connection names the layer: its own
    /// account's, or the system's on an admin's leave, as the management API does. A
    /// terminal names its own layer, and signs in the entry its account's configuration
    /// runs with of that name: its own, else the system's, which only an admin signs in. A
    /// command line attached to a machine, which does not act as its account, names none.
    pub(super) async fn signs_in(
        &self,
        provider: &ProviderName,
        layer: Layer,
    ) -> Result<(Defined, Asker), Refusal> {
        let configs = &self.server.configs;
        match self.viewing.holder()? {
            Holder::Signed(caller) => {
                let account = self.server.stands(Asker::Signed(caller.leave())).await?;
                let sign_in = caller.sign_in;
                let leave = Caller { account, sign_in }.leave_in(layer);
                let leave = leave.map_err(Error::from)?;
                let defined = configs.defined(caller.account.id, layer, provider).await?;
                Ok((defined, Asker::Signed(leave)))
            }
            Holder::Tethered(tethered) => {
                let asker = Asker::Peer(tethered.client);
                let account = self.server.stands(asker).await?;
                let defined = configs.provider(account.id, layer, provider).await?;
                let defined = defined.ok_or_else(|| Error::NoProvider(provider.clone()))?;
                if defined.layer == Layer::System && account.role != Role::Admin {
                    return Err(Error::System(provider.clone()).into());
                }
                Ok((defined, asker))
            }
        }
    }
}
