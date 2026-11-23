//! Read-only inspection, deliberately independent of harness/session startup.

use crate::args::{ProductArgs, SourceArgs};
use crate::tether::{self, Mode, TetherError, Tethering};
use skyhook::product::{Error, Opening, Product, SessionContext};
use skyhook::tool::builtins::Shown;
use skyhook_display::{Account, Accounted, Described, Refusal};
use skyhook_tools::diagnostic::escape_controls;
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
    if let Mode::Tethered(tethering) = mode {
        return tethered(product, request, tethering, output).await;
    }
    match request {
        DumpRequest::Config {
            config, options, ..
        } => {
            let (mut loaded, settings, files) =
                crate::config::load(product, &config, &options).await?;
            let context = SessionContext {
                sessions: &crate::workspace::sessions(&config.workspace),
                opening: Opening::New(None),
            };
            let configured = product.configure(&mut loaded, settings, options.launch(), context);
            for warning in files.warnings(configured.await?.warnings) {
                eprintln!("{name} config: {}", escape_controls(warning));
            }
            for source in &files.report.sources {
                eprintln!(
                    "{name} config: loaded {}",
                    escape_controls(source.display())
                );
            }
            loaded.clone().into_runtime()?;
            let text = loaded.to_yaml()?;
            output.write_all(text.as_bytes())?;
        }
        DumpRequest::Skills(request) => {
            let root = workspace(&request).await?;
            let skills = skyhook::tool::builtins::HostSkills::user().await;
            listing(
                name,
                skills
                    .with_workspace(&root)
                    .await
                    .describe(Shown::Paths)
                    .await,
                output,
            )?;
        }
    }
    Ok(())
}

/// The root a session in `workspace`, which must be a directory, is rooted on.
async fn workspace(workspace: &Path) -> Result<Local, Error> {
    let canonical = crate::workspace::resolve(workspace).await?;
    if !canonical.is_dir() {
        return Err("workspace must be a directory".into());
    }
    Ok(Local::new(canonical))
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

/// The dump of what the server `tethering` names launches the account's sessions of
/// `product` with: the configuration, or the skills its own over the workspace's.
async fn tethered<P: Product, A>(
    product: &P,
    request: DumpRequest<A>,
    tethering: &Tethering,
    output: &mut impl Write,
) -> Result<(), Error> {
    let (profile, schema) = (product.profile(), product.schema());
    match request {
        DumpRequest::Config { config, given, .. } => {
            // What would widen or redefine a session is the server's to decide.
            if let Some(option) = given.into_iter().next() {
                return Err(TetherError::Unavailable(option).into());
            }
            let workspace = &config.workspace;
            let composed = tether::through(tethering, &profile, schema, workspace, async |at| {
                let product = profile.host.clone();
                Ok::<_, Error>(at.call(Account::Configuration { product }).await?)
            });
            let Accounted::Configuration(composed) = composed.await? else {
                return Err(Refusal::Unasked.into());
            };
            Ok(output.write_all(composed.as_bytes())?)
        }
        DumpRequest::Skills(request) => {
            let root = workspace(&request).await?;
            let held = tether::through(tethering, &profile, schema, &request, async |at| {
                Ok::<_, Error>(at.call(Account::Skills).await?)
            });
            let Accounted::Skills(mut skills) = held.await? else {
                return Err(Refusal::Unasked.into());
            };
            // As a session rooted in the workspace layers them: its own over the server's.
            let empty = skyhook::tool::builtins::HostSkills::default();
            let own = empty
                .with_workspace(&root)
                .await
                .describe(Shown::Paths)
                .await;
            skills.skills.extend(own.skills);
            skills.errors.extend(own.errors);
            listing(profile.name(), skills, output)
        }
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
