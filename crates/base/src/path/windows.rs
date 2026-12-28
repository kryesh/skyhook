//! Names Windows can keep as distinct entries of one directory.
use crate::failure::Unkeepable;

/// `name` as Windows compares names, or coarser: each character by the uppercase of its
/// lowercase, where each is one character. Windows upcases each UTF-16 unit one for one, by
/// its volume's table of Unicode's mappings, so names it takes for one are one here too;
/// some it tells apart are one here, and are refused rather than written over one another.
pub fn folded(name: &str) -> String {
    fn one(character: char, mut mapped: impl Iterator<Item = char>) -> char {
        match (mapped.next(), mapped.next()) {
            (Some(one), None) => one,
            _ => character,
        }
    }
    let fold = |character: char| {
        let lower = one(character, character.to_lowercase());
        one(lower, lower.to_uppercase())
    };
    name.chars().map(fold).collect()
}

/// Why Windows refuses `name` as a file's, if it does.
pub fn unkeepable(name: &str) -> Option<Unkeepable> {
    let refused = |character: &char| "/<>:\"|?*\\".contains(*character) || *character < ' ';
    if let Some(character) = name.chars().find(refused) {
        return Some(Unkeepable::Character(character));
    }
    if name.ends_with(['.', ' ']) {
        return Some(Unkeepable::Trailing);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_uppercase();
    let numbered = |device| {
        (stem.strip_prefix(device)).is_some_and(|number| {
            let mut digits = number.chars();
            (digits.next()).is_some_and(|digit| "123456789¹²³".contains(digit))
                && digits.next().is_none()
        })
    };
    let reserved = matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    );
    (reserved || numbered("COM") || numbered("LPT")).then_some(Unkeepable::Reserved)
}
