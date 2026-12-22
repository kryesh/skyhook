//! Streamed or offloaded bytes at one output pointer, including those left behind by
//! unfinished tools.
//!
//! Each pointer is one `job_capture` row in the job's current generation, reserved
//! atomically, so concurrent producers cannot take over another capture.
use super::*;

mod stream;
pub(super) use stream::Content;
pub(crate) use stream::{CompletedCapture, HostOutput};

use skyhook_tools::output::CaptureKind;
use skyhook_tools::target::ExecutionLocation;

/// The files holding the fields of a job that ran at `location`.
pub(super) fn field_files(saved: &Saved, location: &ExecutionLocation) -> Vec<FieldFile> {
    use crate::session::{CaptureBytes, TargetFile};
    let held = |capture: &CaptureRow| {
        let (place, path, bytes) = match &capture.bytes {
            CaptureBytes::Rows => return None,
            CaptureBytes::Spilled { path, extent } => (
                FilePlace::SessionHost,
                path.to_string_lossy().into_owned().into(),
                extent.bytes,
            ),
            CaptureBytes::Target(TargetFile { file, .. }) => (
                FilePlace::Target(location.target.clone()),
                file.path.clone(),
                file.extent.bytes,
            ),
        };
        Some(FieldFile {
            field: capture.pointer.clone(),
            place,
            path,
            bytes,
            unreadable: (saved.unreadable.get(&capture.pointer)).map(ToString::to_string),
        })
    };
    saved.captures.values().filter_map(held).collect()
}

pub(crate) fn available_captures(saved: &Saved, terminal: bool) -> Vec<CaptureDescriptor> {
    // Merely having a value at a registered pointer does not mean that value
    // references the capture (for example, a producer may abandon it and return
    // null). Only the saved document's field references establish completion.
    let complete = terminal
        && saved
            .product
            .as_ref()
            .is_some_and(|product| product.captures_complete);
    // A finished job's capture that took nothing and was never referenced leaves
    // nothing to read.
    let unused = |capture: &&CaptureRow| terminal && capture.empty && !capture.referenced;
    saved
        .captures
        .values()
        .filter(|capture| !unused(capture))
        .map(|capture| CaptureDescriptor {
            output: None,
            field: capture.pointer.clone(),
            // A field whose saved bytes are gone is no complete one.
            complete: complete
                && capture.referenced
                && !saved.unreadable.contains_key(&capture.pointer),
        })
        .collect()
}

/// A running job has no result yet. Its live captures share a page's budget,
/// with a separate continuation at each capture's own pointer.
pub(super) fn live(
    saved: &Saved,
    job: JobId,
    cancellation: &super::super::CancellationToken,
) -> Result<Vec<CaptureDescriptor>, ToolError> {
    let mut captures = available_captures(saved, false);
    let streams = saved.captures.values().filter(|row| !row.empty).count();
    let Some(budget) = CONTENT_BYTES.checked_div(streams) else {
        return Ok(captures);
    };
    for capture in &mut captures {
        let row = &saved.captures[&capture.field];
        if row.empty {
            continue;
        }
        let mut args = OutputArgs::new(job);
        args.limit = Some(LIVE_LINES);
        args.field = Some(capture.field.clone());
        let page = saved
            .bytes(row)
            .and_then(|reader| reader::latest(reader, args, budget, cancellation));
        check_cancelled(cancellation)?;
        let view = match page {
            Ok(None) => continue,
            Ok(Some(page)) => JobView {
                id: Some(job),
                state: Some(JobState::Running),
                presentation: Some(skyhook_display::job::Presentation {
                    preview: Some(OutputPreview::Lines(page)),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Err(error) => JobView::failure(saved.failed(error).to_string(), None, false),
        };
        capture.output = Some(Box::new(view));
    }
    Ok(captures)
}

#[cfg(test)]
pub(super) mod tests {
    pub(crate) use super::stream::StoredCapture;
}
