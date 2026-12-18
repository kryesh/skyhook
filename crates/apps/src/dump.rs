//! Read-only inspection, deliberately independent of harness/session startup.

use crate::args::{ProductArgs, SourceArgs};
use crate::config::Workspace;
use crate::tether::{self, Mode};
use skyhook::product::{Error, Opening, Product, SessionContext};
use skyhook::tool::builtins::{HostSkills, Shown};
use skyhook_base::label::escape_controls;
use skyhook_base::path::TargetPath;
use skyhook_display::{Account, Accounted, Described, Refusal};
use skyhook_worker::local::Local;
use std::{
    io::Write,
    path::{Path, PathBuf},
};

pub enum DumpRequest<A> {
    /// The configuration a new session started with these options would run with. The
    /// selected workspace is used as given, so an explicit file can be inspected even when
    /// the workspace does not exist.
    Config {
        config: SourceArgs,
        options: A,
        /// The product options the command line gave, as it spells them.
        given: Vec<String>,
    },
    /// The skills a session in the workspace would offer; their discovery only needs
    /// the workspace.
    Skills(PathBuf),
}

pub async fn run<P: Product>(
    product: &P,
    request: DumpRequest<impl ProductArgs<P::Launch>>,
    mode: &Mode,
    output: &mut impl Write,
) -> Result<(), Error> {
    let profile = product.profile();
    let name = profile.name();
    let account = async |served, workspace: &Path, request: Account| {
        tether::through(served, &profile, workspace, async |at| {
            Ok::<_, Error>(at.call(request).await?)
        })
        .await
    };
    match (request, mode.served()) {
        (
            DumpRequest::Config {
                config, options, ..
            },
            None,
        ) => {
            let workspace = Workspace::Named(&config.workspace);
            let explicit = config.config.as_deref();
            let (mut loaded, settings, files) =
                crate::config::load(product, workspace, explicit, &options).await?;
            let context = SessionContext {
                sessions: &crate::workspace::sessions(&config.workspace),
                opening: Opening::New(None),
            };
            let configured = product.configure(&mut loaded, settings, options.launch(), context);
            for warning in files.warnings(configured.await?.warnings) {
                eprintln!("{name} config: {}", escape_controls(warning));
            }
            for source in &files.sources {
                eprintln!(
                    "{name} config: loaded {}",
                    escape_controls(source.display())
                );
            }
            let text = loaded.into_runtime()?.config().to_yaml()?;
            Ok(output.write_all(text.as_bytes())?)
        }
        (DumpRequest::Config { config, given, .. }, Some(served)) => {
            // What would widen or redefine a session is the server's to decide.
            if let Some(option) = given.into_iter().next() {
                return Err(served.unavailable(option).into());
            }
            let resolved = crate::workspace::resolve(&config.workspace).await;
            let workspace = resolved.map_err(tether::TetherError::from)?;
            let request = Account::Configuration {
                product: profile.host.clone(),
                workspace: Some(TargetPath::new(workspace.display().to_string())),
            };
            let Accounted::Configuration { document, skipped } =
                account(served, &workspace, request).await?
            else {
                return Err(Refusal::Unasked.into());
            };
            if let Some(skipped) = skipped {
                eprintln!("{name} config: {skipped}");
            }
            Ok(output.write_all(document.as_bytes())?)
        }
        (DumpRequest::Skills(request), served) => {
            let workspace = crate::workspace::resolve(&request).await?;
            if !workspace.is_dir() {
                return Err("workspace must be a directory".into());
            }
            // Workspace skills overlay the user's locally or the account's when served.
            let (host, mut skills) = match served {
                None => (HostSkills::user().await, Described::default()),
                Some(served) => {
                    let Accounted::Skills(skills) =
                        account(served, &workspace, Account::Skills).await?
                    else {
                        return Err(Refusal::Unasked.into());
                    };
                    (HostSkills::default(), skills)
                }
            };
            let local = host.with_workspace(&Local::new(workspace)).await;
            let mut own = local.describe(Shown::Paths).await;
            skills.skills.append(&mut own.skills);
            skills.errors.extend(own.errors);
            listing(name, skills, output)
        }
    }
}

/// Print `described` skills of `name`'s sessions, each error on stderr, failing if there is
/// one.
fn listing(name: &str, described: Described, output: &mut impl Write) -> Result<(), Error> {
    for error in &described.errors {
        eprintln!("{name} skills: {}", escape_controls(error));
    }
    output.write_all(described.text().as_bytes())?;
    match described.errors.len() {
        0 => Ok(()),
        errors => Err(format!("skill inspection encountered {errors} error(s)").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{NoArgs, SourceArgs};
    use skyhook::product::Skyhook;

    /// The dump shows the configuration without a resolvable workspace or a reachable
    /// provider.
    #[tokio::test]
    async fn dump_config_shows_the_configuration() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config.yaml");
        let targets = "targets:\n  hop:\n    host: hop.test\n    transport: {ssh: {}}\n  remote:\n    host: remote.test\n    transport: {ssh: {}}\n    via: hop\n";
        std::fs::write(&config, format!("{}{targets}", crate::tests::CONFIG)).unwrap();
        let config = SourceArgs {
            workspace: root.path().join("absent"),
            config: Some(config),
        };
        let mut output = Vec::new();
        let request = DumpRequest::Config {
            config,
            options: NoArgs {},
            given: Vec::new(),
        };
        run(&Skyhook, request, &Mode::Local, &mut output)
            .await
            .unwrap();
        let dumped = std::str::from_utf8(&output).unwrap();
        skyhook_config::yaml::parse::<skyhook::config::Config>(dumped).unwrap();
        assert!(dumped.contains("via: hop"));
    }

    /// A skill that cannot be read fails the dump, which still lists the others.
    #[tokio::test]
    async fn dump_skills_lists_the_readable_skills_and_fails_on_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let skills = root.path().join(".agents/skills");
        for (name, text) in [
            ("release", "---\ndescription: Release helper\n---\n"),
            ("broken", "---\ndescription: [unterminated\n---\n"),
        ] {
            std::fs::create_dir_all(skills.join(name)).unwrap();
            std::fs::write(skills.join(name).join("SKILL.md"), text).unwrap();
        }
        let request = DumpRequest::<NoArgs>::Skills(root.path().to_owned());
        let mut output = Vec::new();
        assert!(
            run(&Skyhook, request, &Mode::Local, &mut output)
                .await
                .is_err()
        );
        let listed = String::from_utf8(output).unwrap();
        assert!(listed.contains("Release helper") && !listed.contains("broken"));
    }
}
