//! Prompt attachments from the command line or the workspace picker.
use skyhook_media::{Attachment, DecodeError, MAX_IMAGE_BYTES, Refused, Unattachable};
use skyhook_worker::op::FsError;
use std::path::{Path, PathBuf};

/// Why a file could not be attached to a prompt.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("{0}: {1}")]
    Read(PathBuf, #[source] FsError),
    #[error("File reference leaves the workspace")]
    OutsideWorkspace,
    #[error("{0} is not a supported image")]
    NotImage(PathBuf),
    #[error(transparent)]
    Unattachable(#[from] Unattachable),
}

async fn resolve(workspace: &Path, path: &Path) -> Result<PathBuf, AttachmentError> {
    tokio::fs::canonicalize(workspace.join(path))
        .await
        .map_err(|error| AttachmentError::Read(path.to_owned(), error.into()))
}

async fn load(path: PathBuf) -> Result<Attachment, AttachmentError> {
    let bytes = skyhook_worker::fs::read_regular(&path, MAX_IMAGE_BYTES)
        .await
        .map_err(|error| match error {
            FsError::TooLarge { .. } => Unattachable::from(Refused {
                file: Some(path.clone()),
                error: DecodeError::TooLarge,
            })
            .into(),
            error => AttachmentError::Read(path.clone(), error),
        })?;
    Ok(Attachment::of(path, bytes).await?)
}

/// Read a workspace file as a prompt attachment: an image when its bytes are a
/// supported image, otherwise UTF-8 text.
pub async fn read_attachment(workspace: &Path, path: &Path) -> Result<Attachment, AttachmentError> {
    let path = resolve(workspace, path).await?;
    if !path.starts_with(workspace) {
        return Err(AttachmentError::OutsideWorkspace);
    }
    load(path).await
}

/// Read images explicitly named on the command line. The workspace is the base
/// for relative paths, not a boundary on the user's selection.
pub async fn read_images(
    workspace: &Path,
    paths: &[PathBuf],
) -> Result<Vec<Attachment>, AttachmentError> {
    let mut images = Vec::with_capacity(paths.len());
    for path in paths {
        let resolved = resolve(workspace, path).await?;
        match load(resolved).await? {
            image @ Attachment::Image { .. } => images.push(image),
            Attachment::Text { .. } => return Err(AttachmentError::NotImage(path.clone())),
        }
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{assert_matches, fs};

    #[tokio::test]
    async fn explicit_images_can_leave_the_workspace_but_picker_files_cannot() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let outside = root.path().join("shot.png");
        let image = crate::tests::png(b"").await;
        fs::write(&outside, image.bytes()).unwrap();

        let relative = PathBuf::from("../shot.png");
        assert_matches!(
            read_attachment(&workspace, &relative).await,
            Err(AttachmentError::OutsideWorkspace)
        );
        let expected = Attachment::Image {
            file: Some(outside.canonicalize().unwrap()),
            image,
        };
        assert_eq!(
            read_images(&workspace, &[relative, outside]).await.unwrap(),
            [expected.clone(), expected]
        );
    }

    #[tokio::test]
    async fn explicit_images_must_be_regular_files_that_decode_as_images() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let file = root.path().join("shot.png");
        let paths = std::slice::from_ref(&file);
        fs::write(&file, "not an image").unwrap();
        assert_matches!(
            read_images(&workspace, paths).await,
            Err(AttachmentError::NotImage(_))
        );
        fs::write(&file, b"\x89PNG\r\n\x1a\n").unwrap();
        assert_matches!(
            read_images(&workspace, paths).await,
            Err(AttachmentError::Unattachable(Unattachable::Image(_)))
        );
        assert_matches!(
            read_images(&workspace, &["..".into()]).await,
            Err(AttachmentError::Read(_, FsError::NotRegular))
        );
    }
}
