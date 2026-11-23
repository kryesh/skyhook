//! What a host keeps for the front end's account: provider logins, the configuration its
//! sessions run with, and the skills they are offered.
use std::collections::BTreeMap;

use super::logins::{Authorizing, Checked, DeviceCode, ProviderLogin, Settle};
use crate::Operation;
use crate::identity::HostName;
use crate::provider::login::Returned;
use crate::provider::model::ProviderName;
use serde::{Deserialize, Serialize};

/// A chore for the front end's account, which its host performs where it keeps the
/// account.
#[derive(Serialize, Deserialize)]
pub enum Account {
    /// Begin signing `provider` in with the device flow. One under way for the same entry
    /// is replaced.
    LogIn { provider: ProviderName },
    /// Begin signing `provider` in with the browser flow, whose return the front end's
    /// loopback address catches. One under way for the same entry is replaced.
    Authorize { provider: ProviderName },
    /// Hand the host what the browser returned for the front end's browser sign-in of
    /// `provider`, and read the login once that sign-in has ended.
    Returned {
        provider: ProviderName,
        returned: Returned,
    },
    /// `provider`'s login as the host keeps it, read when `settle` says.
    Login {
        provider: ProviderName,
        settle: Settle,
    },
    /// Present `provider`'s login to its service, in a request that spends no quota.
    Check { provider: ProviderName },
    /// The configuration a new session of `product` launches with, as a YAML document:
    /// the shared configuration as the product leaves it, what the host's own layer
    /// defines named with no value.
    Configuration { product: HostName },
    /// The skills the host holds for the account, which its sessions are offered beneath
    /// their workspace's own.
    Skills,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Accounted {
    Device(DeviceCode),
    Authorizing(Authorizing),
    Login(ProviderLogin),
    Checked(Checked),
    Configuration(String),
    Skills(Described),
}

impl Operation for Account {
    type Reply = Accounted;
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Described {
    pub skills: BTreeMap<String, String>,
    pub errors: Vec<String>,
}

impl Described {
    /// Each skill's description, in name order, or that there is none.
    pub fn text(&self) -> String {
        match self.skills.is_empty() {
            true => "skills (empty)\n".to_owned(),
            false => self.skills.values().map(String::as_str).collect(),
        }
    }
}
