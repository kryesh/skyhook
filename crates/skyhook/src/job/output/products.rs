//! Canonical output query and presentation products.
use super::{FieldPointer, Presented, Value};
use skyhook_display::job::{JobState, JobView};
use skyhook_media::ImageRef;

/// What a query selects, by which selectors are present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputSelection {
    /// The whole result with its images: no selector at all.
    WholeWithImages,
    /// The whole result without images: only `context` was given.
    Whole,
    Explicit,
}

/// A manager-produced projection, with attachments from the same job snapshot
/// as its state and presentation metadata. Captures remain append-only live
/// reads.
#[derive(Clone, Debug)]
pub struct PresentedOutput {
    pub state: JobState,
    pub(crate) view: JobView,
    pub images: Vec<ImageRef>,
    /// The files holding the job's fields, as host inspection tells its user.
    pub files: Vec<skyhook_display::job::output::FieldFile>,
    /// What a read that does not reach the job's target found past what the session
    /// holds of the field whose page it selects.
    pub unheld: Option<skyhook_display::job::output::Unheld>,
    /// Where in the field's bytes its page's next page starts, for a page of a field its
    /// target keeps past what the session holds.
    pub next_byte: Option<u64>,
    /// How presenting the view again shows its fields: not at all when it is a
    /// presentation already, else as its saved result's fields are shown.
    pub(super) presented: Presented,
    /// Captures absent from a whole presentation, in the descriptor's order.
    pub(super) capture_targets: Vec<HydrationTarget>,
    /// The pending delivery a model-facing read presented.
    pub(crate) acknowledges: Option<crate::job::Delivery>,
}

/// A capture host inspection pages into its descriptor.
#[derive(Clone, Debug)]
pub(super) struct HydrationTarget {
    /// The descriptor's index among the presentation's captures.
    pub(super) index: usize,
    pub(super) field: FieldPointer,
    pub(super) capture: i64,
}

impl PresentedOutput {
    pub(super) fn attach_capture(
        &mut self,
        index: usize,
        page: Result<PresentedOutput, crate::tool::ToolError>,
    ) {
        let Some(capture) = self
            .view
            .presentation
            .as_mut()
            .and_then(|presentation| presentation.captures.as_mut()?.get_mut(index))
        else {
            return;
        };
        capture.output = Some(Box::new(match page {
            Ok(page) => page.view,
            Err(error) => JobView::failure(error.to_string(), None, false),
        }));
    }
    pub fn into_parts(self) -> (JobState, Value, Vec<ImageRef>) {
        (self.state, self.view.into_value(), self.images)
    }
    /// The view as a tool's output, its result.
    pub(crate) fn into_output(self) -> crate::tool::ToolOutput {
        let presented = self.presented.at(&FieldPointer::result());
        crate::tool::ToolOutput::new(self.view.into_value())
            .with_images(self.images)
            .with_presented(presented)
    }
    pub fn into_job_view(self) -> JobView {
        self.view
    }
    /// The view, with the files holding the job's fields, as host inspection reads it:
    /// refused where it selects past what the session holds of a field.
    pub fn into_inspection(self) -> Result<skyhook_display::Inspected, skyhook_display::Refusal> {
        match self.unheld {
            Some(unheld) => Err(skyhook_display::Refusal::Unheld(unheld)),
            None => Ok(skyhook_display::Inspected {
                view: self.view,
                files: self.files,
                next_byte: self.next_byte,
            }),
        }
    }
}
