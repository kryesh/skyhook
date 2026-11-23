//! A display connection's provider sign-ins: of the entry that defines the provider for
//! its account, which the server's [logins](crate::logins) run and keep.

use skyhook_display::{Refusal, provider::model::ProviderName};

use super::Front;
use crate::{
    Error,
    account::{Asker, Role},
    layer::Layer,
    logins::Defined,
};

impl Front {
    /// The entry that defines `provider` for the connection's account, refused where it
    /// is the system's and the account is not an admin now; and who asks there.
    pub(super) async fn signs_in(
        &self,
        provider: &ProviderName,
    ) -> Result<(Defined, Asker), Refusal> {
        let asker = self.viewing.asker();
        let account = self.server.stands(asker).await?;
        let defined = self
            .server
            .configs
            .provider(account.id, Layer::User, provider);
        let defined = defined.await?;
        let defined = defined.ok_or_else(|| Error::NoProvider(provider.clone()))?;
        if defined.layer == Layer::System && account.role != Role::Admin {
            return Err(Error::System(provider.clone()).into());
        }
        Ok((defined, asker))
    }
}
