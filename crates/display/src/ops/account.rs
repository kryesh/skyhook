//! What a host keeps for the front end's account: provider logins, the configuration its
//! sessions run with, and the skills they are offered.
use std::collections::BTreeMap;

use super::logins::{Authorizing, Checked, DeviceCode, ProviderLogin, Settle};
use crate::identity::HostName;
use crate::provider::login::Returned;
use crate::provider::model::ProviderName;
use serde::{Deserialize, Serialize};
use skyhook_base::decode::Layer;
use skyhook_base::path::TargetPath;

/// A chore for the front end's account, which its host performs where it keeps the
/// account. A sign-in names the layer whose entry of the provider it is of: the front
/// end's own, or the system's, which only a signed-in admin's connection signs in.
#[derive(Serialize, Deserialize)]
pub enum Account {
    /// Begin signing `layer`'s entry `provider` in with the device flow. One under way for
    /// the same entry is replaced.
    LogIn {
        provider: ProviderName,
        layer: Layer,
    },
    /// Begin signing the front end's own entry `provider` in with the browser flow, whose
    /// return its loopback address catches. One under way for the same entry is replaced.
    Authorize { provider: ProviderName },
    /// Hand the host what the browser returned for the front end's browser sign-in of
    /// `provider`, and read the login once that sign-in has ended.
    Returned {
        provider: ProviderName,
        returned: Returned,
    },
    /// The login of `layer`'s entry `provider` as the host keeps it, read when `settle`
    /// says.
    Login {
        provider: ProviderName,
        layer: Layer,
        settle: Settle,
    },
    /// Present the login of `layer`'s entry `provider` to its service, in a request that
    /// spends no quota.
    Check {
        provider: ProviderName,
        layer: Layer,
    },
    /// Sign `layer`'s entry `provider` out: its kept login is forgotten and its sign-in
    /// under way ends. Answered with the login as it is then.
    LogOut {
        provider: ProviderName,
        layer: Layer,
    },
    /// End the sign-in of `layer`'s entry `provider` under way, keeping the login it
    /// keeps. Answered with the login as it is then.
    Cancel {
        provider: ProviderName,
        layer: Layer,
    },
    /// The configuration a new session of `product` launches with, as a YAML document:
    /// the shared configuration as the product leaves it, each entry the host's own layer
    /// defines as the account may read it and each value it defines named with no value;
    /// with what the workspace a session of the front end would be opened in sets of it,
    /// on the machine every one of its sessions is rooted on, that workspace `workspace`.
    Configuration {
        product: HostName,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<TargetPath>,
    },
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
    /// The configuration, and why its workspace's file was not used where it was not.
    Configuration {
        document: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skipped: Option<String>,
    },
    Skills(Described),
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
