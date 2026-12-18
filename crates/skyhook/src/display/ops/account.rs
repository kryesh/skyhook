//! What a host keeps for the front end's account: provider logins, the configuration its
//! sessions run with, and the skills they are offered.

use crate::display::local::{Aside, Sessions};
use skyhook_display::{Account, Accounted};
use skyhook_display::{Perform, Refusal};

impl Perform<Sessions> for Account {
    async fn perform(self, on: &Sessions) -> Result<Accounted, Refusal> {
        on.host().account(self, Aside(on)).await
    }
}
