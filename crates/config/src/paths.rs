//! Where a user's Skyhook configuration is kept, which every program that reads it shares.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub const CONFIG_FILE: &str = "config.yaml";

/// Skyhook's user configuration directories, most preferred first:
/// `$XDG_CONFIG_HOME/skyhook`, then `.config/skyhook` in the user's home directory.
pub fn user_config_directories() -> Vec<PathBuf> {
    config_directories(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::home_dir().map(PathBuf::into_os_string),
    )
}

/// The user's [`CONFIG_FILE`]: the one in the most preferred configuration directory
/// that has one, else where the most preferred directory would keep it. None where
/// there is no configuration directory.
pub fn user_config_file() -> Option<PathBuf> {
    config_file(user_config_directories(), Path::exists)
}

fn config_file(directories: Vec<PathBuf>, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let candidates: Vec<_> = (directories.into_iter())
        .map(|directory| directory.join(CONFIG_FILE))
        .collect();
    let existing = candidates.iter().find(|candidate| exists(candidate));
    existing.or(candidates.first()).cloned()
}

fn config_directories(xdg: Option<OsString>, home: Option<OsString>) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(root) = xdg.filter(|root| !root.is_empty()) {
        directories.push(PathBuf::from(root).join("skyhook"));
    }
    if let Some(home) = home.filter(|home| !home.is_empty()) {
        let fallback = PathBuf::from(home).join(".config/skyhook");
        if !directories.contains(&fallback) {
            directories.push(fallback);
        }
    }
    directories
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_empty_roots_and_deduplicates_directories() {
        assert!(config_directories(None, None).is_empty());
        assert!(config_directories(Some("".into()), Some("".into())).is_empty());
        assert_eq!(
            config_directories(Some("".into()), Some("/home/me".into())),
            [PathBuf::from("/home/me/.config/skyhook")]
        );
        assert_eq!(
            config_directories(Some("/home/me/.config".into()), Some("/home/me".into())),
            [PathBuf::from("/home/me/.config/skyhook")]
        );
        assert_eq!(
            config_directories(Some("/xdg".into()), Some("/home/me".into())),
            [
                PathBuf::from("/xdg/skyhook"),
                PathBuf::from("/home/me/.config/skyhook")
            ]
        );
    }

    /// The file is the first directory's that exists, else the first directory's.
    #[test]
    fn the_config_file_is_the_first_that_exists() {
        let directories = || vec![PathBuf::from("/xdg"), PathBuf::from("/home")];
        let file = |exists: &'static str| {
            config_file(directories(), move |path| path == Path::new(exists))
        };
        assert_eq!(file("/home/config.yaml"), Some("/home/config.yaml".into()));
        assert_eq!(file("/none"), Some("/xdg/config.yaml".into()));
        assert_eq!(config_file(Vec::new(), |_| true), None);
    }
}
