//! A failure as the columns every store that keeps one holds it in: its kind, a provider
//! failure's class, and the text a refusal, a provider failure or another failure says.

use skyhook_display::provider::ProviderErrorKind;
use skyhook_display::session::{Failure, FailureKind};

use super::{Cells, DbResult, Selected, corrupt, spelled};

spelled!(FailureKind, ProviderErrorKind);

/// The columns of `failure`: its kind, its provider class and its text.
pub fn failure_cells(failure: &Failure) -> (FailureKind, Option<ProviderErrorKind>, Option<&str>) {
    let (provider, detail) = match failure {
        Failure::Refused(detail) | Failure::Other(detail) => (None, Some(detail)),
        Failure::OutputLimit => (None, None),
        Failure::Provider(message, kind) => (Some(*kind), Some(message)),
    };
    (failure.kind(), provider, detail.map(String::as_str))
}

impl Selected for Failure {
    fn select(cells: &mut Cells<'_>) -> DbResult<Self> {
        let (kind, provider, detail) = cells.read()?;
        Ok(match (kind, detail, provider) {
            (FailureKind::Refused, Some(detail), None) => Failure::Refused(detail),
            (FailureKind::OutputLimit, None, None) => Failure::OutputLimit,
            (FailureKind::Provider, Some(message), Some(kind)) => Failure::Provider(message, kind),
            (FailureKind::Other, Some(detail), None) => Failure::Other(detail),
            _ => return Err(corrupt("failure detail does not match its kind")),
        })
    }
}
