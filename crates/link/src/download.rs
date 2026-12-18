//! Peers can fetch a matching executable even when their link version is too old
//! to connect. This proof is independent of the link's messages and versions.

use std::time::{SystemTime, UNIX_EPOCH};

use skyhook_base::{hex::Digest, host::Platform};

use crate::{Identity, PublicKey, identity::Signature};

/// The canonical path below the server's base URL, including its leading slash.
pub fn path(platform: Platform) -> String {
    format!("/download/daemon/{platform}")
}

const SCHEME: &str = "Skyhook-Download";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn message(path: &str, seconds: u64) -> String {
    format!("skyhook-download\n{seconds}\n{path}")
}

/// The whole `Authorization` header value for a GET of [`path`].
pub fn authorization(identity: &Identity, path: &str) -> String {
    authorized_at(identity, path, now())
}

fn authorized_at(identity: &Identity, path: &str, seconds: u64) -> String {
    let signature = identity.sign(message(path, seconds).as_bytes());
    let signature = Digest::from_bytes(signature.0);
    format!("{SCHEME} {}.{seconds}.{signature}", identity.public_key())
}

/// The signer of a fresh proof for `path`. The server must still check enrolment.
pub fn signer(authorization: &str, path: &str) -> Option<PublicKey> {
    signer_at(authorization, path, now())
}

fn signer_at(authorization: &str, path: &str, now: u64) -> Option<PublicKey> {
    let (scheme, proof) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let (key, rest) = proof.split_once('.')?;
    let (seconds, signature) = rest.split_once('.')?;
    let seconds = seconds.parse::<u64>().ok()?;
    if now.abs_diff(seconds) > 300 {
        return None;
    }
    let key = PublicKey(*Digest::from_hex(key)?.as_bytes());
    let signature = Signature(*Digest::from_hex(signature)?.as_bytes());
    key.signed(message(path, seconds).as_bytes(), &signature)
        .then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 0.8.2 wire format, signed independently with the Ed25519 seed 00..1f.
    #[test]
    fn the_download_proof_is_stable_and_only_admits_its_path_while_fresh() {
        let document = Digest::<48>::from_hex(
            "302e020100300506032b657004220420\
             000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        )
        .unwrap();
        let identity = Identity::from_pkcs8(document.as_bytes()).unwrap();
        let platform = Platform::parse("linux-x86_64").unwrap();
        let path = path(platform);
        let proof = "Skyhook-Download \
            03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8.1700000000.\
            fd1d4780b9472f582de7598fb1da791099e80d21e69d95190a5eb95b63bc6300\
            c5e2d729694d5adf9fdb33c1f7fcb0c231f4c904a910fef8fbb5144c507bd209";
        let time = 1_700_000_000;
        assert_eq!(authorized_at(&identity, &path, time), proof);
        for now in [time - 300, time + 300] {
            assert_eq!(signer_at(proof, &path, now), Some(identity.public_key()));
        }
        for now in [time - 301, time + 301] {
            assert_eq!(signer_at(proof, &path, now), None);
        }
        assert_eq!(
            signer_at(proof, "/download/daemon/linux-aarch64", time),
            None
        );
    }
}
