//! Where a user's Skyhook configuration is kept, and a workspace's, which every program
//! that reads it shares.
use std::{ffi::OsString, path::PathBuf};

pub const CONFIG_FILE: &str = "config.yaml";
/// Skyhook's directory within a workspace, which keeps the workspace's own [`CONFIG_FILE`].
pub const WORKSPACE_DIRECTORY: &str = ".skyhook";

/// Skyhook's user configuration directories, most preferred first:
/// `$XDG_CONFIG_HOME/skyhook`, then `.config/skyhook` in the user's home directory.
pub fn user_config_directories() -> Vec<PathBuf> {
    config_directories(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::home_dir().map(PathBuf::into_os_string),
    )
}

/// The user files considered when no explicit path is supplied.
pub fn user_files(name: &str) -> impl Iterator<Item = PathBuf> + '_ {
    user_config_directories()
        .into_iter()
        .map(move |directory| directory.join(name))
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
}
