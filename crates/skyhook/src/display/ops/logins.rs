//! Signing a provider in where the sessions are hosted, for the front end's account: the
//! host keeps the login, and its tokens never cross. In the browser flow the front end
//! opens the browser and catches its return, and the host exchanges it.
use crate::provider::dialect::CheckError;
use skyhook_display::Checked;
use skyhook_display::provider::login::AccountUsage;

pub fn checked(checked: Result<AccountUsage, CheckError>) -> Checked {
    match checked {
        Ok(usage) => Checked::Accepted(usage),
        Err(CheckError::Required(required)) => Checked::Required(required.reason),
        Err(CheckError::Failed(error)) => Checked::Failed(error.to_string()),
    }
}
