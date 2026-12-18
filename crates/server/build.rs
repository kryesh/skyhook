//! Names the directory the web client is staged in to the code that embeds it, and
//! rebuilds the server when it changes. A release build embeds the files rust-embed finds
//! there as it expands, and cargo follows each file it embedded but not the directory it
//! listed.

/// Where the web client is staged, from this package's directory.
const WEB: &str = "../../target/web";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=SKYHOOK_WEB={WEB}");
    // A debug build finds the directory by the path it had as the build expanded, which
    // names nothing unless the directory was there: a client staged later would go unread.
    std::fs::create_dir_all(WEB).expect("the web client's directory is made");
    // A debug build reads the directory as it starts.
    if std::env::var("PROFILE").as_deref() == Ok("release") {
        println!("cargo:rerun-if-changed={WEB}");
        let page = std::path::Path::new(WEB).join("index.html");
        assert!(
            page.is_file(),
            "a release server embeds its web client: {} is missing; `just build-web-release` stages it",
            page.display()
        );
    }
}
