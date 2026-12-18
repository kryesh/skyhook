use serde::{Deserialize, Serialize};
use skyhook_base::{
    failure::{Failure, Fault, Operation as Step, Subject},
    path::TargetPath,
};
use skyhook_worker::{
    local::Local,
    op::{Events, Never, Operation},
};

use crate::{
    Root,
    answer::{FOUND, Found, Refusal},
    git::{Walked, walk},
    workspace,
};

/// The files below the directory `dir` whose paths match the glob `pattern`, as
/// `.gitignore` patterns match: hidden files among them, and, in the worktree of the
/// repository the workspace is in, none its ignore rules exclude, as [`Tree`](crate::Tree)
/// leaves them out. `dir` resolves in the workspace when it is not absolute.
#[derive(Debug, Deserialize, Serialize)]
pub struct Find {
    pub dir: TargetPath,
    pub pattern: String,
}

impl Operation for Find {
    type On = Root;
    type Event = Never;
    type End = Found;
    type Error = Refusal;

    async fn perform(self, root: &Root, events: Events<Never>) -> Result<Found, Refusal> {
        let local: &Local = root.as_ref();
        let dir = workspace::existing(local, self.dir)
            .await
            .map_err(Refusal::Path)?;
        let path = dir.path.clone();
        let refused = move |fault: Fault| {
            Refusal::Path(Failure::at(Step::Inspect, Subject::path(&path), fault))
        };
        if !dir.directory {
            return Err(refused(Fault::GlobRoot));
        }
        let mut pattern = ignore::overrides::OverrideBuilder::new(dir.path.native());
        let pattern = pattern
            .add(&self.pattern)
            .and_then(|pattern| pattern.build());
        let pattern = pattern.map_err(|_| refused(Fault::GlobPattern))?;
        let (root, workspace) = (root.clone(), local.authorization_root().to_owned());
        skyhook_base::blocking(move || {
            let repo = (root.repository(&workspace)?)
                .filter(|repo| dir.path.native().starts_with(&repo.worktree.top));
            let mut found = Found {
                paths: Vec::new(),
                more: false,
            };
            for walked in walk(vec![dir.path.native().to_owned()], repo.as_ref()) {
                if events.is_closed() {
                    let stopped = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
                    return Err(refused(Fault::from(stopped)));
                }
                let Walked::File(path) = walked else {
                    continue;
                };
                if !pattern.matched(&path, false).is_whitelist() {
                    continue;
                }
                if found.paths.len() == FOUND {
                    found.more = true;
                    break;
                }
                let named = path.strip_prefix(&workspace).unwrap_or(&path);
                found.paths.push(named.to_string_lossy().into_owned());
            }
            Ok(found)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{bounded, root};

    /// A search finds the files below its directory that match, as the workspace names
    /// them, up to [`FOUND`] and saying there are more; one outside the workspace names
    /// them whole. Outside a repository no ignore file is read, so none hides a file.
    #[tokio::test]
    async fn a_search_is_bounded() {
        let (root, directory) = root();
        let top = directory.path();
        std::fs::create_dir(top.join("many")).unwrap();
        for at in 0..=FOUND {
            std::fs::write(top.join(format!("many/{at}.rs")), "").unwrap();
        }
        std::fs::write(top.join(".gitignore"), "kept.rs\n").unwrap();
        std::fs::write(top.join("kept.rs"), "").unwrap();
        std::fs::write(top.join("other.txt"), "").unwrap();
        let find = |dir: &str, pattern: &str| {
            let (dir, pattern) = (TargetPath::new(dir), pattern.to_owned());
            root.run(Find { dir, pattern }).end()
        };
        let Ok(found) = bounded(find(".", "kept.rs")).await;
        let kept = Found {
            paths: vec!["kept.rs".to_owned()],
            more: false,
        };
        assert_eq!(found, Ok(kept));
        let Ok(found) = bounded(find("many", "*.rs")).await;
        let found = found.unwrap();
        assert_eq!((found.paths.len(), found.more), (FOUND, true));
        let outside = tempfile::tempdir().unwrap();
        let there = outside.path().join("there.rs");
        std::fs::write(&there, "").unwrap();
        let Ok(found) = bounded(find(outside.path().to_str().unwrap(), "*.rs")).await;
        let there = there.to_string_lossy().into_owned();
        assert_eq!(found.unwrap().paths, [there]);
    }
}
