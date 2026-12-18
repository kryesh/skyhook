//! Labels: display text that something outside a program wrote, such as what a peer
//! calls itself or what an OIDC provider calls an account's holder, kept to one short
//! line that a log line or a listing shows as it is; and any such text, of any length,
//! with its controls escaped.

use unicode_general_category::{GeneralCategory, get_general_category};

/// The most characters a label has.
pub const CHARACTERS: usize = 64;

/// Whether `character` prints as itself: no control, format (such as a bidirectional
/// override or a zero-width space), line or paragraph separator, private-use or
/// unassigned character does.
fn printable(character: char) -> bool {
    !matches!(
        get_general_category(character),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
    )
}

/// The label nearest to `text`, which is any text at all: its first printable
/// characters, without the spaces around them. None when that leaves nothing.
pub fn nearest(text: &str) -> Option<String> {
    let kept = text.chars().filter(|character| printable(*character));
    let kept: String = kept.take(CHARACTERS).collect();
    match kept.trim() {
        "" => None,
        label => Some(label.to_owned()),
    }
}

/// Whether `text` is a label as it stands: 1 to `most` characters, every one printable,
/// and neither the first nor the last a space.
pub fn is_label(text: &str, most: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= most
        && text.chars().all(printable)
        && text.trim() == text
}

/// Show control characters as escapes, so untrusted names and messages can
/// neither drive a terminal nor fake line structure.
pub fn escape_controls(value: impl std::fmt::Display) -> String {
    let mut output = String::new();
    for character in value.to_string().chars() {
        if character.is_control() {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}
