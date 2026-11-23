//! The handshake that authenticates every connection of a link, whatever it is for.
//! Each message is MessagePack in one binary message, fields in order:
//!
//! 1. The server sends a challenge: a nonce it made for this connection.
//! 2. The peer answers with its proof: its public key, its signature over the bytes
//!    below, the version it speaks, what it is, and an enrolment token if it has one.
//! 3. The server answers with its verdict: admitted, with the name it lists the peer
//!    by, or refused with a [`Refusal`].
//!
//! Each end gives the other as long for each of these as a link lets an admitted
//! connection stay silent, and no longer for anything else it sends meanwhile.
//!
//! # What a proof signs
//!
//! ```text
//! "skyhook-link-proof\0"     this handshake's tag
//! length, u32 big-endian     of the server's URL
//! the server's URL           as the peer was configured with it, as `ServerUrl` writes it
//! purpose, one byte          1 machine control, 2 client control, 3 stream, 4 display
//! link version               u32 big-endian
//! protocol version           u32 big-endian
//! nonce, 32 bytes            the challenge's
//! ```
//!
//! So a proof is good for one connection (the nonce), at the server the peer meant to
//! reach (a server that relays another's challenge is known by another URL), at one
//! endpoint (the purpose), and it states its version under the peer's signature.
//!
//! A server compares nothing secret here: whom it admits, and whether an enrolment
//! token is one it issued, is its own to decide from what the peer [proved](Proven).

use std::io;

use serde::{Deserialize, Serialize};
use skyhook_worker::target::Platform;

use crate::{
    endpoint::{Endpoint, Purpose, ServerUrl, Version},
    identity::{Identity, PublicKey, Signature, random},
    socket::{Socket, decode, receive, send},
};

const TAG: &[u8] = b"skyhook-link-proof\0";

type Nonce = [u8; 32];

#[derive(Deserialize, Serialize)]
struct Challenge {
    #[serde(with = "serde_bytes")]
    nonce: Nonce,
}

#[derive(Deserialize, Serialize)]
struct Proof<'a> {
    key: PublicKey,
    signature: Signature,
    version: Version,
    name: &'a str,
    platform: Platform,
    #[serde(borrow)]
    token: Option<&'a str>,
}

#[derive(Deserialize, Serialize)]
enum Verdict {
    Admitted { name: String },
    Refused(Refusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, Deserialize, Serialize)]
pub enum Refusal {
    /// The proof's signature is not the key's over what this endpoint expects: the
    /// peer does not hold the key, was configured with another URL than the server
    /// knows itself by, or made its proof for another purpose.
    #[error("the server could not verify this peer's signature for its URL and endpoint")]
    Signature,
    #[error("this peer is not enrolled and presented no enrolment token")]
    Unknown,
    #[error("the server did not accept the enrolment token")]
    Token,
    /// The token enrols the peer, but the name it asked for is another's of the peers
    /// that may not share one.
    #[error("the name this peer asked for is taken")]
    NameTaken,
    #[error("this peer's key was revoked")]
    Revoked,
    /// Another daemon of the machine's key holds a connection that answers: the machine is
    /// served, and this one is not wanted.
    #[error("another daemon is connected as this machine")]
    Connected,
    #[error("this peer speaks another version than the server's, {server}")]
    Version { server: Version },
}

/// The bytes a proof signs; see the [module](self).
fn signed(server: &ServerUrl, purpose: Purpose, version: Version, nonce: &Nonce) -> Vec<u8> {
    let url = server.as_str().as_bytes();
    let length = u32::try_from(url.len()).expect("a URL is far shorter than 4 GiB");
    [
        TAG,
        &length.to_be_bytes(),
        url,
        &[purpose.tag()],
        &version.link.to_be_bytes(),
        &version.protocol.to_be_bytes(),
        nonce,
    ]
    .concat()
}

#[derive(Debug, thiserror::Error)]
pub enum Unadmitted {
    #[error(transparent)]
    Socket(#[from] io::Error),
    #[error(transparent)]
    Refused(Refusal),
}

/// The peer's half: prove to the server that challenges on `socket` that this end
/// holds `identity`, presenting `token` should the server not know the key; the name
/// the server lists the peer by. A server that does not send its challenge or its
/// verdict in time fails the socket as timed out.
pub(crate) async fn present(
    socket: &mut impl Socket,
    endpoint: &Endpoint<'_>,
    identity: &Identity,
    name: &str,
    token: Option<&str>,
) -> Result<String, Unadmitted> {
    let challenge = receive(socket).await?;
    let Challenge { nonce } = decode(&challenge)?;
    let version = endpoint.version();
    let message = signed(endpoint.server, endpoint.purpose, version, &nonce);
    let proof = Proof {
        key: identity.public_key(),
        signature: identity.sign(&message),
        version,
        name,
        platform: Platform::current(),
        token,
    };
    send(socket, &proof).await?;
    let verdict = receive(socket).await?;
    match decode(&verdict)? {
        Verdict::Admitted { name } => Ok(name),
        Verdict::Refused(refusal) => Err(Unadmitted::Refused(refusal)),
    }
}

/// A connection whose peer proved it holds its key, for the endpoint it dialed, and
/// awaits the server's verdict.
pub struct Proven<S> {
    socket: S,
    pub presented: Presented,
}

/// What a peer that proved it holds `key` says of itself: enough for a server to decide
/// whom it admits. The version it states is the server's to compare with its own.
#[derive(Debug)]
pub struct Presented {
    pub key: PublicKey,
    /// A name to show for it, such as its host name.
    pub name: String,
    pub platform: Platform,
    /// The enrolment token it presents, if it has one. Tokens must be compared in
    /// constant time.
    pub token: Option<String>,
    pub version: Version,
}

/// The server's half, first: challenge the peer on `socket` and check its proof for
/// `endpoint`. A proof its key did not sign for this endpoint is refused here, and the
/// peer told so. A peer that does not answer the challenge in time fails the socket as
/// timed out.
pub async fn challenge<S: Socket>(
    mut socket: S,
    endpoint: &Endpoint<'_>,
) -> Result<Proven<S>, Unadmitted> {
    let nonce = random();
    send(&mut socket, &Challenge { nonce }).await?;
    let message = receive(&mut socket).await?;
    let proof: Proof = decode(&message)?;
    let message = signed(endpoint.server, endpoint.purpose, proof.version, &nonce);
    if !proof.key.signed(&message, &proof.signature) {
        return Err(refuse(&mut socket, Refusal::Signature).await);
    }
    let presented = Presented {
        key: proof.key,
        name: proof.name.to_owned(),
        platform: proof.platform,
        token: proof.token.map(str::to_owned),
        version: proof.version,
    };
    Ok(Proven { socket, presented })
}

impl<S: Socket> Proven<S> {
    /// Admit the peer, telling it `name`, the name the server lists it by.
    pub async fn admit(mut self, name: String) -> io::Result<S> {
        send(&mut self.socket, &Verdict::Admitted { name }).await?;
        Ok(self.socket)
    }

    pub async fn refuse(mut self, refusal: Refusal) -> Unadmitted {
        refuse(&mut self.socket, refusal).await
    }
}

async fn refuse(socket: &mut impl Socket, refusal: Refusal) -> Unadmitted {
    match send(socket, &Verdict::Refused(refusal)).await {
        Ok(()) => Unadmitted::Refused(refusal),
        Err(error) => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use futures_util::SinkExt as _;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role as End};

    use super::*;
    use crate::{
        Role, Tungstenite,
        socket::{Sent, keep_alive},
        tests::{PROTOCOL, TOKEN, bounded, pair, server, silenced},
    };

    const CONTROL: Purpose = Purpose::Control(Role::Machine);

    fn endpoint(server: &ServerUrl, purpose: Purpose) -> Endpoint<'_> {
        let protocol = PROTOCOL;
        Endpoint {
            server,
            purpose,
            protocol,
        }
    }

    /// What the peer and the server came to in one handshake: a peer dialing `dialed`,
    /// presenting `token`, and a server at `served` that lists what the peer proved as
    /// `listed`, or refuses it for `refusal`.
    async fn shake(
        dialed: Endpoint<'_>,
        served: Endpoint<'_>,
        identity: &Identity,
        token: Option<&str>,
        refusal: Option<Refusal>,
    ) -> (
        Result<String, Unadmitted>,
        Result<(PublicKey, Option<String>, Version), Unadmitted>,
    ) {
        let (mut near, far) = pair();
        let presenting = present(&mut near, &dialed, identity, "peer", token);
        let deciding = async {
            let proven = challenge(far, &served).await?;
            let Presented {
                key,
                ref token,
                version,
                ..
            } = proven.presented;
            let proved = (key, token.clone(), version);
            match refusal {
                Some(refusal) => Err(proven.refuse(refusal).await),
                None => Ok(proven.admit("listed".into()).await.map(|_| proved)?),
            }
        };
        bounded(async { tokio::join!(presenting, deciding) }).await
    }

    /// A proof checked for the endpoint it was made for shows the server the peer's key,
    /// token and version, and the peer is told the server's verdict: the name it is
    /// listed by, or why it is refused. A proof made for another endpoint or another
    /// server's URL is refused, as is one by a peer that presents a key it does not hold.
    #[tokio::test]
    async fn a_proof_made_for_its_endpoint_shows_who_the_peer_is_and_hears_the_verdict() {
        let identity = Identity::generate();
        let (server, other) = (server(), "https://other.example".parse().unwrap());
        let control = endpoint(&server, CONTROL);
        let protocol = PROTOCOL + 1;
        let newer = Endpoint {
            protocol,
            ..control
        };
        let (presented, proved) = shake(newer, control, &identity, Some(TOKEN), None).await;
        assert_eq!(presented.unwrap(), "listed");
        let stated = (
            identity.public_key(),
            Some(TOKEN.to_owned()),
            newer.version(),
        );
        assert_eq!(proved.unwrap(), stated);
        let refusal = Refusal::Version {
            server: control.version(),
        };
        let (presented, _) = shake(newer, control, &identity, None, Some(refusal)).await;
        assert!(matches!(presented, Err(Unadmitted::Refused(told)) if told == refusal));
        for dialed in [
            endpoint(&server, Purpose::Stream),
            endpoint(&server, Purpose::Control(Role::Client)),
            endpoint(&other, CONTROL),
        ] {
            let (presented, proved) = shake(dialed, control, &identity, None, None).await;
            let signature =
                |told: &Unadmitted| matches!(told, Unadmitted::Refused(Refusal::Signature));
            let refused = presented.err().is_some_and(|told| signature(&told));
            assert!(
                refused && proved.err().is_some_and(|told| signature(&told)),
                "{dialed:?}"
            );
        }

        let (mut near, far) = pair();
        let forging = async {
            let Challenge { nonce } = decode(&receive(&mut near).await.unwrap()).unwrap();
            let version = control.version();
            let message = signed(&server, CONTROL, version, &nonce);
            let proof = Proof {
                key: identity.public_key(),
                signature: Identity::generate().sign(&message),
                version,
                name: "peer",
                platform: Platform::current(),
                token: None,
            };
            send(&mut near, &proof).await.unwrap();
        };
        let (proven, ()) = bounded(async { tokio::join!(challenge(far, &control), forging) }).await;
        assert!(matches!(
            proven,
            Err(Unadmitted::Refused(Refusal::Signature))
        ));
    }

    /// Neither half waits on the other for longer than a link lets a connection stay
    /// silent: a server gives up on a peer that pings rather than answer its challenge
    /// and on one that takes nothing it is sent, and a peer on a server that never
    /// challenges it.
    #[tokio::test(start_paused = true)]
    async fn a_handshake_left_unanswered_times_out() {
        let (identity, server) = (Identity::generate(), server());
        let control = endpoint(&server, CONTROL);
        let timed_out = |error: &io::Error| error.kind() == io::ErrorKind::TimedOut;

        let (mut near, far) = pair();
        let pinging = async {
            let mut pings = keep_alive();
            loop {
                pings.tick().await;
                near.send(Sent::Ping).await.unwrap();
            }
        };
        let proven = silenced(async {
            tokio::select! {
                proven = challenge(far, &control) => proven,
                _ = pinging => unreachable!("the pings never end"),
            }
        });
        assert!(matches!(proven.await, Err(Unadmitted::Socket(error)) if timed_out(&error)));

        // Too little room for the challenge, and nobody reading at the other end.
        let (_near, far) = tokio::io::duplex(16);
        let far = Tungstenite::new(WebSocketStream::from_raw_socket(far, End::Server, None).await);
        let proven = silenced(challenge(far, &control)).await;
        assert!(matches!(proven, Err(Unadmitted::Socket(error)) if timed_out(&error)));

        let (mut near, _far) = pair();
        let presented = silenced(present(&mut near, &control, &identity, "peer", None)).await;
        assert!(matches!(presented, Err(Unadmitted::Socket(error)) if timed_out(&error)));
    }
}
