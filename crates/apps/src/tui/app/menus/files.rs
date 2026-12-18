//! The workspace file picker, which attaches a file to the draft.
use super::{Item, MenuKind, MenuLoaded};
use crate::tui::app::{App, Work};
use crate::tui::editor::TextField;
use std::path::PathBuf;

const MAX_FILE_MENU_ITEMS: usize = 10_000;

/// Build output and dependency trees, skipped even where no ignore file lists them.
const SKIPPED_DIRECTORIES: [&str; 2] = ["target", "node_modules"];

/// Workspace files by relative path, as ignore files leave them visible, in a git
/// repository or not.
fn workspace_files(root: &std::path::Path) -> Vec<Item<PathBuf>> {
    let walk = ignore::WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(|entry| {
            let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
            !(directory
                && SKIPPED_DIRECTORIES
                    .iter()
                    .any(|name| entry.file_name() == *name))
        })
        .sort_by_file_path(Ord::cmp)
        .build();
    let files = walk
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()));
    files
        .take(MAX_FILE_MENU_ITEMS)
        .map(|entry| {
            let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
            Item::new(relative.to_path_buf(), relative.display().to_string(), "")
        })
        .collect()
}

impl App {
    /// Open the workspace file picker; `at` follows an `@` typed in the composer.
    pub(in crate::tui::app) fn open_files(&mut self, at: Option<usize>) {
        self.open(
            "Attach workspace file",
            MenuKind::Files(vec![], self.reads.ticket.clone(), at),
        );
        let id = self.menu.as_ref().unwrap().id;
        let root = self.workspace.to_path_buf();
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let items = workspace_files(&root);
            let _ = tx.send(Work::MenuLoaded(MenuLoaded::Files(id, items)));
        });
    }
    pub(super) fn attach_file(
        &mut self,
        path: &std::path::Path,
        draft: super::Ticket,
        at: Option<usize>,
    ) {
        let Some((editor, pending)) = self.attachment_target(&draft) else {
            return;
        };
        // Consume the picker's `@` on selection, before another edit or
        // selection can move it while the read is in flight.
        if let Some(at) = at.filter(|&at| at > 0 && editor.text().get(at - 1..at) == Some("@")) {
            editor.delete(at - 1..at);
        }
        *pending += 1;
        let root = self.workspace.to_path_buf();
        let path = root.join(path);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = skyhook::attachment::read_attachment(&root, &path).await;
            let _ = tx.send(Work::File { draft, result });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::queue::Edit;
    use super::super::super::tests::*;
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers as M};
    use skyhook_media::Attachment;
    use std::assert_matches;

    #[tokio::test]
    async fn file_menu_preserves_non_unicode_paths_and_attaches_images() {
        use std::os::unix::ffi::OsStringExt;
        let (_root, mut app) = draft_fixture().await;
        let workspace = app.workspace.to_path_buf();
        let relative = PathBuf::from(std::ffi::OsString::from_vec(b"file-\xff.txt".to_vec()));
        std::fs::write(workspace.join(&relative), "file contents").unwrap();
        let bytes = png();
        std::fs::write(workspace.join("shot.png"), &bytes).unwrap();
        let items = workspace_files(&workspace);
        let mut rx = capture_work(&mut app);
        let canonical = |path: &PathBuf| Some(workspace.join(path).canonicalize().unwrap());
        let text = Attachment::Text {
            file: canonical(&relative),
            content: "file contents".into(),
        };
        let image = PathBuf::from("shot.png");
        let png = Attachment::Image {
            file: canonical(&image),
            image: skyhook_media::Image::decode(bytes).await.unwrap(),
        };
        for (path, expected) in [(relative, text), (image, png)] {
            app.open(
                "Files",
                MenuKind::Files(items.clone(), app.reads.ticket.clone(), None),
            );
            let selected = items.iter().position(|item| item.value == path);
            app.menu.as_mut().unwrap().select(selected.unwrap());
            app.choose();
            let Work::File { result, .. } = recv(&mut rx).await else {
                panic!("file read")
            };
            assert_eq!(result.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn file_menu_leaves_out_ignored_hidden_and_build_files_outside_git() {
        let (_root, app) = draft_fixture().await;
        let workspace = app.workspace.clone();
        for (path, text) in [
            (".skyhook/state.json", "{}"),
            (".gitignore", "build/\n"),
            ("build/out.txt", "ignored"),
            ("node_modules/left-pad/index.js", "dependency"),
            ("target/debug/app", "build output"),
            ("src/lib.rs", "shown"),
        ] {
            let path = workspace.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let files = workspace_files(&workspace);
        let files: Vec<_> = files.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(files, ["src/lib.rs"]);
    }

    #[tokio::test]
    async fn saving_an_edit_waits_for_its_files_not_the_drafts() {
        use crate::tui::app::QueuedInputId;
        let (_root, mut app) = draft_fixture().await;
        let mut rx = capture_work(&mut app);
        app.queue_stopped = true;
        app.submit("original".into());
        let path = PathBuf::from("notes.txt");
        std::fs::write(app.workspace.join(&path), "notes").unwrap();
        app.editor.set("draft".into());
        app.attach_file(&path, app.reads.ticket.clone(), None);
        let draft = recv(&mut rx).await;
        key(&mut app, KeyCode::Enter, M::NONE);
        assert_eq!(app.editor.text(), "draft");

        app.edit_queued(QueuedInputId::Unsent(app.queue[0].id));
        app.editor.set("replacement".into());
        key(&mut app, KeyCode::Char('@'), M::SHIFT);
        app.menu
            .as_mut()
            .unwrap()
            .filter(|input| input.set("notes".into()));
        worked(&mut app, &mut rx, |app| {
            !app.menu.as_ref().unwrap().filtered().is_empty()
        })
        .await;
        key(&mut app, KeyCode::Enter, M::NONE);
        let selected = recv(&mut rx).await;
        app.attach_file(
            std::path::Path::new("missing"),
            app.reads.ticket.clone(),
            None,
        );
        let failed = recv(&mut rx).await;
        for read in [selected, failed] {
            key(&mut app, KeyCode::Enter, M::NONE);
            assert_eq!(app.queue[0].submission.text, "original");
            assert!(app.editing());
            app.work(read);
        }
        key(&mut app, KeyCode::Enter, M::NONE);
        let saved = &app.queue[0].submission;
        assert_eq!(saved.text, "replacement");
        assert_matches!(saved.attachments.as_slice(), [Attachment::Text { content, .. }] if content == "notes");
        assert_eq!(app.editor.text(), "draft");
        app.work(draft);
        assert_eq!(app.editor.attachments().len(), 1);
    }

    #[tokio::test]
    async fn typed_at_sign_is_kept_unless_a_file_replaces_it() {
        let (_root, mut app) = draft_fixture().await;
        std::fs::write(app.workspace.join("notes.txt"), "notes").unwrap();
        let mut rx = capture_work(&mut app);
        app.editor.set("mail user".into());
        key(&mut app, KeyCode::Char('@'), M::SHIFT);
        assert!(matches!(
            app.menu.as_ref().unwrap().kind,
            MenuKind::Files(..)
        ));
        key(&mut app, KeyCode::Esc, M::NONE);
        assert!(app.menu.is_none());
        assert_eq!(app.editor.text(), "mail user@");
        key(&mut app, KeyCode::Char('@'), M::SHIFT);
        app.menu
            .as_mut()
            .unwrap()
            .filter(|input| input.set("notes".into()));
        worked(&mut app, &mut rx, |app| {
            !app.menu.as_ref().unwrap().filtered().is_empty()
        })
        .await;
        // An edit requested before the picker opened can arrive before
        // selection. The file still belongs to the draft that typed `@`.
        app.work(Work::QueueEdit {
            row: skyhook_display::agent::RowId(1),
            result: Ok(skyhook_display::Queued {
                text: "edit".into(),
                ..Default::default()
            }),
        });
        key(&mut app, KeyCode::Enter, M::NONE);
        // The cancelled picker's listing can still arrive before the file read.
        worked(
            &mut app,
            &mut rx,
            |app| matches!(&app.edit, Edit::Open(edit) if !edit.draft.attachments().is_empty()),
        )
        .await;
        assert_eq!(app.editor.text(), "edit");
        assert!(app.editor.attachments().is_empty());
        app.discard_edit();
        // The chosen file consumes only the `@` that opened its picker.
        assert_eq!(app.editor.text(), "mail user@");
        assert_matches!(
            app.editor.attachments(),
            [a] if matches!(&**a, Attachment::Text { file: Some(_), content } if content == "notes")
        );
    }
}
