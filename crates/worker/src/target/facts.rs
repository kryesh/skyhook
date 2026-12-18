//! What a target reports about itself.
use serde::{Deserialize, Serialize};
use skyhook_base::host::Platform;
use skyhook_base::path::TargetPath;

/// This machine's name, as it knows itself; empty when it has none to give.
pub fn computer_name() -> String {
    #[cfg(unix)]
    {
        let mut name = [0u8; 256];
        // SAFETY: `name` is writable for its whole length, which is passed with it.
        let result = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) };
        let end = name
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(name.len());
        match result {
            0 => String::from_utf8_lossy(&name[..end]).into_owned(),
            _ => String::new(),
        }
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// What a target reports about itself as a connection opens: what tools that run
/// there need of its environment.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Facts {
    /// Shell text runs in its operating system's [`Os::shell`](skyhook_base::host::Os::shell).
    pub platform: Platform,
    pub zone: TimeZone,
    /// The connection's authorization root, as the target resolved it.
    pub authorization_root: TargetPath,
    /// Its user's [Skyhook cache directory](crate::fs::cache), where it keeps what it
    /// holds for sessions; none when its user has none, or none whose path is text.
    pub cache: Option<TargetPath>,
}

/// A machine's time zone as it read it: the IANA name of the zone its clock follows,
/// when it has one, and its offset from UTC in seconds then.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TimeZone {
    pub name: Option<String>,
    pub offset: i32,
}

/// Where the clock reads a zone `TZ` names, as `chrono::Local` looks for it.
const ZONE_DIRECTORIES: [&str; 4] = [
    "/usr/share/zoneinfo",
    "/share/zoneinfo",
    "/etc/zoneinfo",
    "/usr/share/lib/zoneinfo",
];

impl TimeZone {
    /// This machine's zone now, named as the clock that gives its offset selects it.
    pub fn local() -> Self {
        let tz = std::env::var("TZ").ok();
        let name = zone_name(tz.as_deref(), is_zone, || {
            iana_time_zone::get_timezone().ok()
        });
        let offset = chrono::Local::now().offset().local_minus_utc();
        Self { name, offset }
    }
}

/// The zone `tz`, the `TZ` value, selects: the zone it names, `:` aside; none when it
/// gives a rule or nothing rather than a name; the `system` zone without it.
fn zone_name(
    tz: Option<&str>,
    is_zone: impl Fn(&str) -> bool,
    system: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let Some(tz) = tz else {
        return system();
    };
    let name = tz.strip_prefix(':').unwrap_or(tz);
    is_zone(name).then(|| name.to_owned())
}

/// Whether `name` is a zone of the tz database the clock reads.
fn is_zone(name: &str) -> bool {
    let relative = std::path::Path::new(name);
    let within = relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    !name.is_empty()
        && within
        && ZONE_DIRECTORIES
            .iter()
            .any(|directory| std::path::Path::new(directory).join(relative).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TZ` selects the zone it names, as the clock does, and only an offset when it
    /// gives a rule; without it the system's zone is named.
    #[test]
    fn tz_names_the_zone_the_clock_follows() {
        let known = |name: &str| name == "Asia/Tokyo";
        let system = || Some("Etc/UTC".to_owned());
        let tokyo = Some("Asia/Tokyo".to_owned());
        for (tz, expected) in [
            (Some("Asia/Tokyo"), tokyo.clone()),
            (Some(":Asia/Tokyo"), tokyo),
            (Some("JST-9"), None),
            (Some(""), None),
            (None, Some("Etc/UTC".to_owned())),
        ] {
            assert_eq!(zone_name(tz, known, system), expected, "{tz:?}");
        }
    }
}
