//! The secrets the server issues: what signs a request in, and what enrols a peer.

use std::fmt;

use skyhook_base::hex::{Digest, Sha256};

/// A secret the server issues and its holder presents: 256 random bits, written as 64
/// hexadecimal digits. A store keeps only its SHA-256 and finds what the token stands
/// for by that, so a token is never compared byte by byte with what a caller sent, and
/// none can be read back out of a store.
pub(crate) struct Token(Digest<32>);

impl Token {
    pub(crate) fn generate() -> Self {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).expect("the system's random source is available");
        Self(Digest::from_bytes(bytes))
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        Digest::from_hex(text).map(Self)
    }

    pub(crate) fn reveal(&self) -> String {
        self.0.to_string()
    }

    /// What a store keeps of the token.
    pub(crate) fn hash(&self) -> Vec<u8> {
        Sha256::of(self.0.as_bytes()).as_bytes().to_vec()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(..)")
    }
}
