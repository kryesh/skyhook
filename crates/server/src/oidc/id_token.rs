//! The ID token a flow ends with: checked against the provider's keys and the flow, and
//! read for whom it is of and what it says of them.

use jsonwebtoken::{
    DecodingKey, Header, Validation, decode, decode_header,
    errors::ErrorKind,
    jwk::{Jwk, JwkSet, KeyAlgorithm, PublicKeyUse},
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Map, Number, Value};

use super::{AdminRole, Error, OidcSettings, fetch::Discovered};
use crate::account::{Claimed, Identity, Nickname, Role};

/// How far the provider's clock may be from the server's.
const LEEWAY: u64 = 60;

/// The most bytes a subject has, as OpenID Connect has it.
const SUBJECT: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Unverified {
    #[error("the ID token is malformed")]
    Malformed,
    #[error("the ID token is signed with an algorithm the provider does not sign with")]
    Algorithm,
    #[error("the ID token is signed with no key of the provider's")]
    Key,
    #[error("the ID token's signature is not its signer's")]
    Signature,
    #[error("the ID token is of another issuer")]
    Issuer,
    #[error("the ID token is for another client")]
    Audience,
    #[error("the ID token has expired")]
    Expired,
    #[error("the ID token is not valid yet")]
    Early,
    #[error("the ID token is of another sign-in")]
    Nonce,
    #[error("the ID token's subject is no subject")]
    Subject,
}

/// A time as a token gives it, in seconds since 1970, read as `jsonwebtoken` reads
/// `exp`: a fraction of a second rounds to the nearest second.
#[derive(Deserialize)]
#[serde(try_from = "Number")]
struct NumericDate(u64);

impl TryFrom<Number> for NumericDate {
    type Error = &'static str;

    fn try_from(number: Number) -> Result<Self, Self::Error> {
        let fractional = || {
            let seconds = number.as_f64()?;
            let fits = seconds.is_finite() && seconds >= 0.0 && seconds < u64::MAX as f64;
            fits.then(|| seconds.round() as u64)
        };
        let seconds = number.as_u64().or_else(fractional);
        seconds
            .map(Self)
            .ok_or("a time is a number of seconds since 1970")
    }
}

/// A claim that holds: the boolean `true`, or the string `"true"`, which some providers
/// send instead.
#[derive(Deserialize)]
#[serde(try_from = "Value")]
struct Holds;

impl TryFrom<Value> for Holds {
    type Error = &'static str;

    fn try_from(claim: Value) -> Result<Self, Self::Error> {
        match claim {
            Value::Bool(true) => Ok(Self),
            Value::String(text) if text == "true" => Ok(Self),
            _ => Err("a claim holds by true or \"true\""),
        }
    }
}

/// An ID token's claims, as far as the server reads them. Those that verify it are
/// read strictly; those that only name or describe whom it is of are absent when they
/// are not what they should be, which refuses no sign-in.
#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: Value,
    azp: Option<String>,
    nonce: Option<String>,
    iat: NumericDate,
    #[serde(default, deserialize_with = "usable")]
    preferred_username: Option<String>,
    #[serde(default, deserialize_with = "usable")]
    email: Option<String>,
    #[serde(default, deserialize_with = "usable")]
    email_verified: Option<Holds>,
    #[serde(default, deserialize_with = "usable")]
    nickname: Option<String>,
    #[serde(default, deserialize_with = "usable")]
    name: Option<String>,
}

fn usable<'de, D: Deserializer<'de>, T: DeserializeOwned>(claim: D) -> Result<Option<T>, D::Error> {
    Ok(T::deserialize(Value::deserialize(claim)?).ok())
}

/// An ID token that verified: its claims as read, and all of them for a claim the
/// deployment names.
pub(super) struct Verified {
    claims: Claims,
    all: Map<String, Value>,
}

impl Discovered {
    /// The claims of `token`, once it verifies as an ID token for `settings`' client,
    /// from its issuer, for the flow that sent `nonce`, signed with one of the
    /// provider's keys by an algorithm the provider signs with.
    pub(super) async fn verify(
        &self,
        token: &str,
        settings: &OidcSettings,
        nonce: &str,
    ) -> Result<Verified, Error> {
        let header = decode_header(token).map_err(|_| Unverified::Malformed)?;
        if !self.algorithms.contains(&header.alg) {
            return Err(Unverified::Algorithm.into());
        }
        let mut validation = Validation::new(header.alg);
        validation.leeway = LEEWAY;
        validation.validate_nbf = true;
        validation.set_issuer(&[settings.issuer.as_str()]);
        validation.set_audience(&[&settings.client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let decoded = |keys: &JwkSet| {
            let all = decode::<Map<String, Value>>(token, &key(keys, &header)?, &validation);
            all.map_err(|error| unverified(error.kind()))
        };
        // A token the keys as last fetched do not verify may be signed with one the
        // provider has added or replaced since: they are fetched again, once. Every token
        // verified is one the provider gave for a code, so the fetches are as many as the
        // codes it grants.
        let all = match decoded(&self.keys()) {
            Err(Unverified::Key | Unverified::Signature) => decoded(&*self.refresh().await?),
            decoded => decoded,
        };
        let all = all?.claims;
        let claims: Claims = serde_json::from_value(Value::Object(all.clone()))
            .map_err(|_| Unverified::Malformed)?;
        check(&claims, settings, nonce)?;
        Ok(Verified { claims, all })
    }
}

/// The one key of `keys` fit to verify a token `header` heads: of the id it names, where
/// it names one, and of its algorithm, its use and its family. None, or more than one,
/// verifies nothing.
fn key(keys: &JwkSet, header: &Header) -> Result<DecodingKey, Unverified> {
    let fits = |jwk: &&Jwk| {
        let common = &jwk.common;
        (header.kid.as_ref()).is_none_or(|kid| common.key_id.as_ref() == Some(kid))
            && (common.key_algorithm)
                .is_none_or(|algorithm| algorithm == KeyAlgorithm::from(header.alg))
            && (common.public_key_use.as_ref()).is_none_or(|used| *used == PublicKeyUse::Signature)
    };
    let mut fitting = (keys.keys.iter().filter(fits))
        .filter_map(|jwk| DecodingKey::from_jwk(jwk).ok())
        .filter(|key| key.family() == header.alg.family());
    match (fitting.next(), fitting.next()) {
        (Some(key), None) => Ok(key),
        _ => Err(Unverified::Key),
    }
}

fn unverified(error: &ErrorKind) -> Unverified {
    match error {
        ErrorKind::InvalidSignature => Unverified::Signature,
        ErrorKind::InvalidAlgorithm => Unverified::Algorithm,
        ErrorKind::ExpiredSignature => Unverified::Expired,
        ErrorKind::ImmatureSignature => Unverified::Early,
        ErrorKind::InvalidIssuer => Unverified::Issuer,
        ErrorKind::InvalidAudience => Unverified::Audience,
        _ => Unverified::Malformed,
    }
}

/// What OpenID Connect asks of an ID token beyond what its signature and its standard
/// claims' checks prove.
fn check(claims: &Claims, settings: &OidcSettings, nonce: &str) -> Result<(), Unverified> {
    // The token's issuer and its audience's including this client were checked with its
    // signature; a token for several clients names the one it was issued to.
    let several = claims
        .aud
        .as_array()
        .is_some_and(|audiences| audiences.len() > 1);
    match claims.azp.as_deref() {
        Some(party) if party != settings.client_id.as_str() => return Err(Unverified::Audience),
        None if several => return Err(Unverified::Audience),
        _ => {}
    }
    let now = jsonwebtoken::get_current_timestamp();
    if claims.iat.0 > now + LEEWAY {
        return Err(Unverified::Early);
    }
    if claims.nonce.as_deref() != Some(nonce) {
        return Err(Unverified::Nonce);
    }
    if claims.sub.is_empty() || claims.sub.len() > SUBJECT {
        return Err(Unverified::Subject);
    }
    Ok(())
}

impl Verified {
    /// Whom the token is of, and what an account takes from it: a name from a verified
    /// `email`, which its holder cannot choose to be another's, else from the
    /// `preferred_username` claim; a nickname from the `nickname` claim, else from
    /// `name`; and the role `admin` gives, if it is set.
    pub(super) fn account(self, admin: Option<&AdminRole>) -> (Identity, Claimed) {
        let Self { claims, all } = self;
        let email = claims.email.filter(|_| claims.email_verified.is_some());
        let name = (email.as_deref().and_then(crate::account::claimed_name)).or_else(|| {
            (claims.preferred_username.as_deref()).and_then(crate::account::claimed_name)
        });
        let nickname = (claims.nickname.as_deref().and_then(Nickname::reported))
            .or_else(|| claims.name.as_deref().and_then(Nickname::reported));
        let role = admin.map(|admin| match admin.holds(&all) {
            true => Role::Admin,
            false => Role::User,
        });
        let identity = Identity {
            issuer: claims.iss,
            subject: claims.sub,
        };
        (
            identity,
            Claimed {
                name,
                nickname,
                role,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair},
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use jsonwebtoken::Algorithm;
    use serde_json::json;

    use super::*;

    /// A token is verified by the one key its id, algorithm and family fit: of an EC and
    /// an EdDSA key under one id, in either order, the EdDSA key, and of two that fit,
    /// neither.
    #[test]
    fn a_token_is_verified_by_the_one_key_that_fits() {
        let random = SystemRandom::new();
        let ed = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let ed = Ed25519KeyPair::from_pkcs8(ed.as_ref()).unwrap();
        let x = URL_SAFE_NO_PAD.encode(ed.public_key().as_ref());
        let okp = json!({"kty": "OKP", "crv": "Ed25519", "x": x, "kid": "key", "use": "sig"});
        let ec = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let ec = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, ec.as_ref()).unwrap();
        let point = ec.public_key().as_ref();
        let (x, y) = (
            URL_SAFE_NO_PAD.encode(&point[1..33]),
            URL_SAFE_NO_PAD.encode(&point[33..]),
        );
        let ec = json!({"kty": "EC", "crv": "P-256", "x": x, "y": y, "kid": "key"});
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some("key".to_owned());
        let verifying = |keys: &[&Value]| {
            let set: JwkSet = serde_json::from_value(json!({"keys": keys})).unwrap();
            key(&set, &header).map(drop)
        };
        assert_eq!(verifying(&[&okp, &ec]), Ok(()));
        assert_eq!(verifying(&[&ec, &okp]), Ok(()));
        assert_eq!(verifying(&[&okp, &okp]), Err(Unverified::Key));
    }
}
