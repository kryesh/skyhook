//! Local passwords: what is presented, what is kept of it, and the hashing between.

use std::{fmt, str::FromStr};

use argon2::{
    Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version,
    password_hash::phc::{self, Output, Salt},
};
use serde::Deserialize;
use skyhook::db::{Cell, Cells, DbResult, Turn, corrupt};
use zeroize::Zeroizing;

/// A password as someone presents it, to sign in or to make it an account's: any text
/// but none. It is never shown, and is wiped when dropped.
#[derive(Clone, Deserialize)]
#[serde(try_from = "String")]
pub struct Password(Zeroizing<String>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("a password must not be empty")]
pub struct EmptyPassword;

impl TryFrom<String> for Password {
    type Error = EmptyPassword;

    fn try_from(text: String) -> Result<Self, EmptyPassword> {
        let text = Zeroizing::new(text);
        match text.is_empty() {
            true => Err(EmptyPassword),
            false => Ok(Self(text)),
        }
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Password(..)")
    }
}

/// What the store keeps of a password: its Argon2id hash with the cost and the salt
/// that made it, in PHC text. A hash is checked at the cost it carries, so one made
/// before the cost changed, or made elsewhere, still checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordHash(phc::PasswordHash);

/// Text that is not an Argon2id hash a password can be checked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an Argon2id hash with its salt and output")]
pub struct InvalidPasswordHash;

impl FromStr for PasswordHash {
    type Err = InvalidPasswordHash;

    fn from_str(text: &str) -> Result<Self, InvalidPasswordHash> {
        let hash = phc::PasswordHash::new(text).map_err(|_| InvalidPasswordHash)?;
        let checkable = hash.algorithm == Algorithm::Argon2id.ident()
            && hash.salt.is_some()
            && hash.hash.is_some()
            && (hash.version).is_none_or(|version| Version::try_from(version).is_ok())
            && Params::try_from(&hash).is_ok();
        checkable.then_some(Self(hash)).ok_or(InvalidPasswordHash)
    }
}

impl Cell for PasswordHash {
    fn take(cells: &mut Cells<'_>) -> DbResult<Self> {
        let hash = cells.text()?.parse();
        hash.map_err(|error| corrupt(format!("a stored password hash: {error}")))
    }
}

impl PasswordHash {
    /// The hash of `password` at [`COST`], with a new salt. It blocks for as long as
    /// hashing takes.
    pub fn of(password: &Password) -> Result<Self, HashError> {
        let hash = argon2id().hash_password(password.0.as_bytes());
        hash.map(Self).map_err(HashError)
    }

    pub fn text(&self) -> String {
        self.0.to_string()
    }
}

/// A password someone proved they hold, as the hash the store held of it then. The
/// check takes a moment in which that password may be replaced, so whatever is written
/// on the strength of the proof is written only while this is still the account's hash.
#[derive(Debug)]
pub(crate) struct Proven(String);

impl Proven {
    pub(crate) fn stored(&self) -> &str {
        &self.0
    }
}

/// What a new hash costs to make and to check: 64 MiB of memory and three passes over
/// it, the profile RFC 9106 recommends where memory is limited, a tenth of a second or
/// so of one core. It asks for one lane, not that profile's four: this implementation
/// fills lanes one after another, so more of them would only let hardware that fills
/// them at once check guesses faster than the server checks passwords. Raising the
/// cost needs no conversion: see [`PasswordHash`].
const COST: Params = match Params::new(64 * 1024, 3, 1, None) {
    Ok(cost) => cost,
    Err(_) => panic!("the cost is within Argon2's limits"),
};

fn argon2id() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, COST)
}

/// A hash no password has, at [`COST`], so that checking a password against it takes
/// what checking it against an account's hash takes.
fn decoy() -> phc::PasswordHash {
    let decoy = || -> argon2::password_hash::Result<_> {
        Ok(phc::PasswordHash {
            algorithm: Algorithm::Argon2id.ident(),
            version: Some(Version::V0x13.into()),
            params: (&COST).try_into()?,
            salt: Some(Salt::new(&[0; 16])?),
            hash: Some(Output::new(&[0; 32])?),
        })
    };
    decoy().expect("a hash of constants is well formed")
}

/// Hashing failed before it produced a hash: the system gave no salt.
#[derive(Debug, thiserror::Error)]
#[error("hashing a password failed: {0}")]
pub struct HashError(argon2::password_hash::Error);

/// Makes and checks password hashes, one at a time, off the async workers. Anyone can
/// ask for a check by trying to sign in, so taking turns is what bounds the memory and
/// the processor that hashing holds, to one hash's worth.
#[derive(Default)]
pub(crate) struct Hasher(Turn);

impl Hasher {
    pub(crate) async fn hash(&self, password: Password) -> Result<PasswordHash, HashError> {
        self.0.take(move || PasswordHash::of(&password)).await
    }

    /// The proof that `password` is the one `hash` was made of, if it is. Without a
    /// hash to check it against, it does the work of a check all the same and proves
    /// nothing, so a caller cannot tell an account that has no password, or a name
    /// that has no account, from a wrong password by how long the answer takes.
    pub(crate) async fn proves(
        &self,
        password: Password,
        hash: Option<PasswordHash>,
    ) -> Option<Proven> {
        let check = move || {
            let (hash, kept) = match hash {
                Some(hash) => (hash.0, true),
                None => (decoy(), false),
            };
            let matched = argon2id().verify_password(password.0.as_bytes(), &hash);
            (matched.is_ok() && kept).then(|| Proven(hash.to_string()))
        };
        self.0.take(check).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The hash of `password` at the least cost Argon2 has.
    pub(crate) fn cheap(password: &str) -> PasswordHash {
        let cost = Params::new(Params::MIN_M_COST, Params::MIN_T_COST, 1, None).unwrap();
        let argon2id = Argon2::new(Algorithm::Argon2id, Version::V0x13, cost);
        PasswordHash(argon2id.hash_password(password.as_bytes()).unwrap())
    }
}
