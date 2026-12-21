//! A machine's operating system and architecture.
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::enums::NamedEnum;

#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    NamedEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Os {
    Linux,
    Windows,
}

impl Os {
    /// The shell that runs shell text here, as an agent's context names it.
    pub const fn shell(self) -> &'static str {
        match self {
            Self::Linux => "sh",
            Self::Windows => "powershell-5.1",
        }
    }

    /// What an executable's file name ends with here.
    pub const fn executable_suffix(self) -> &'static str {
        match self {
            Self::Linux => "",
            Self::Windows => ".exe",
        }
    }
}

/// `uname -m` aliases parse to the canonical spelling.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, Hash, NamedEnum)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    #[serde(alias = "amd64")]
    X86_64,
    #[serde(alias = "arm64")]
    Aarch64,
}

/// A machine's operating system and architecture.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct Platform {
    pub os: Os,
    pub arch: Arch,
}

impl Platform {
    /// The platform `name` spells as `<os>-<arch>`, as it is displayed.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let (os, arch) = name.split_once('-')?;
        Some(Self {
            os: os.parse().ok()?,
            arch: arch.parse().ok()?,
        })
    }

    /// This machine's.
    pub const fn current() -> Self {
        Self {
            os: if cfg!(windows) {
                Os::Windows
            } else {
                Os::Linux
            },
            arch: if cfg!(target_arch = "aarch64") {
                Arch::Aarch64
            } else {
                Arch::X86_64
            },
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}-{}", self.os, self.arch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_parse_canonical_spellings_and_aliases() {
        let platform = Platform::parse("linux-x86_64").unwrap();
        assert_eq!(platform.to_string(), "linux-x86_64");
        assert_eq!(Platform::parse("linux-amd64"), Some(platform));
        assert_eq!("arm64".parse::<Arch>().unwrap(), Arch::Aarch64);
        assert!(Platform::parse("linux-riscv64").is_none());
        assert!(Platform::parse("darwin-x86_64").is_none());
    }
}
