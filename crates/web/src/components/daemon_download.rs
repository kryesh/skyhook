//! The daemon for one of the platforms the server holds, as a download and as the commands
//! that fetch it with the enrolment token and start it.

use leptos::prelude::*;
use skyhook_base::host::{Arch, Os, Platform};

use skyhook_display::code::Language;

use super::{Button, Code, CodeBlock, IconName, Segment, Segmented, Size, Variant};

/// The commands that fetch the daemon for `platform` from `server` and start it, the token
/// left for the person to put in, in the shell that runs them.
fn commands(server: &str, platform: Platform) -> Code {
    let path = format!("download/daemon/{platform}");
    let (lines, shell) = match platform.os {
        Os::Windows => (
            vec![
                format!("$env:SKYHOOK_SERVER = '{server}'"),
                "$env:SKYHOOK_ENROLMENT_TOKEN = '[YOUR TOKEN]'".to_owned(),
                format!("Invoke-WebRequest \"$env:SKYHOOK_SERVER/{path}\" `"),
                "  -Headers @{ Authorization = \"Bearer $env:SKYHOOK_ENROLMENT_TOKEN\" } `"
                    .to_owned(),
                "  -OutFile skyhook-daemon.exe".to_owned(),
                ".\\skyhook-daemon.exe".to_owned(),
            ],
            "powershell",
        ),
        Os::Linux => (
            vec![
                format!("export SKYHOOK_SERVER={server} SKYHOOK_ENROLMENT_TOKEN=[YOUR TOKEN]"),
                format!("curl -fLo skyhook-daemon \"$SKYHOOK_SERVER/{path}\" \\"),
                "  -H \"Authorization: Bearer $SKYHOOK_ENROLMENT_TOKEN\"".to_owned(),
                "chmod +x skyhook-daemon".to_owned(),
                "./skyhook-daemon".to_owned(),
            ],
            "sh",
        ),
    };
    Code::Text {
        text: lines.join("\n"),
        language: Some(Language::Named(shell.to_owned())),
        mark: None,
    }
}

#[component]
pub fn DaemonDownload(
    /// The platforms the server holds a daemon for.
    platforms: Vec<Platform>,
    #[prop(into)] platform: Signal<Platform>,
    #[prop(into)] on_platform: Callback<Platform>,
    /// The address machines name the server by.
    #[prop(into)]
    server: String,
) -> impl IntoView {
    // Each system's platforms together, the most common machine of each first.
    let mut platforms = platforms;
    platforms.sort_by_key(|platform| (platform.os.as_str(), platform.arch != Arch::X86_64));
    let options: Vec<Segment> = (platforms.iter())
        .map(|platform| Segment::new(platform.to_string(), platform.to_string()))
        .collect();
    let held = !platforms.is_empty();
    let pick = move |name: String| {
        if let Some(platform) = Platform::parse(&name) {
            on_platform.run(platform);
        }
    };
    let value = Signal::derive(move || platform.get().to_string());
    let href = Signal::derive(move || format!("download/daemon/{}", platform.get()));
    let lines = move || {
        let code = commands(server.trim_end_matches('/'), platform.get());
        view! { <CodeBlock code=code/> }
    };
    view! {
        <div class="daemon-download">
            {held.then(|| view! {
                <div class="daemon-download-pick">
                    <Segmented size=Size::Row mono=true options=options value=value on_change=pick/>
                    <Button label="Download" variant=Variant::Neutral size=Size::Row icon=IconName::Download href=Some(href) download=true/>
                </div>
            })}
            {lines}
        </div>
    }
}
