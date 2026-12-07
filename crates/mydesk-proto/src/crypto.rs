//! Device identity keys, the Noise_XX end-to-end channel and SPAKE2 password helpers.
//!
//! The relay only ever sees Noise ciphertext. Password authentication runs inside the
//! channel and is bound to the Noise handshake hash, so a man in the middle (including a
//! malicious server) cannot complete it without knowing the password.

use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use sha2::Sha256;
use snow::StatelessTransportState;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufWriter, ReadHalf, WriteHalf,
};

use crate::framing::{read_frame, write_frame};
use crate::messages::SessionMsg;

pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const NOISE_MAX_MSG: usize = 65535;
const NOISE_TAG: usize = 16;
/// Plaintext bytes per Noise message: one flag byte plus payload.
const CHUNK_PAYLOAD: usize = NOISE_MAX_MSG - NOISE_TAG - 1;
/// Upper bound for one reassembled session message.
pub const MAX_SESSION_MSG: usize = 32 * 1024 * 1024;

/// Long-term identity of a device.
pub struct DeviceKeys {
    pub signing: SigningKey,
    pub noise_private: [u8; 32],
    pub noise_public: [u8; 32],
}

impl DeviceKeys {
    pub fn generate() -> Self {
        let signing = SigningKey::generate(&mut OsRng);
        let kp = snow::Builder::new(NOISE_PARAMS.parse().expect("valid noise params"))
            .generate_keypair()
            .expect("keypair generation");
        let mut noise_private = [0u8; 32];
        let mut noise_public = [0u8; 32];
        noise_private.copy_from_slice(&kp.private);
        noise_public.copy_from_slice(&kp.public);
        Self {
            signing,
            noise_private,
            noise_public,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(96);
        v.extend_from_slice(&self.signing.to_bytes());
        v.extend_from_slice(&self.noise_private);
        v.extend_from_slice(&self.noise_public);
        v
    }

    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        ensure!(b.len() == 96, "invalid key file length {}", b.len());
        let mut sk = [0u8; 32];
        sk.copy_from_slice(&b[..32]);
        let mut noise_private = [0u8; 32];
        noise_private.copy_from_slice(&b[32..64]);
        let mut noise_public = [0u8; 32];
        noise_public.copy_from_slice(&b[64..]);
        Ok(Self {
            signing: SigningKey::from_bytes(&sk),
            noise_private,
            noise_public,
        })
    }

    pub fn signing_public(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        self.signing.sign(data).to_bytes().to_vec()
    }
}

pub fn verify_signature(public: &[u8; 32], data: &[u8], signature: &[u8]) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(public) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(signature) else {
        return false;
    };
    key.verify(data, &sig).is_ok()
}

type BoxStream = Box<dyn AsyncStream>;
pub trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}

/// Established end-to-end encrypted channel.
pub struct SecureChannel {
    pub sender: SecureSender,
    pub receiver: SecureReceiver,
    pub handshake_hash: Vec<u8>,
    pub remote_static: [u8; 32],
}

pub struct SecureSender {
    w: BufWriter<WriteHalf<BoxStream>>,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

pub struct SecureReceiver {
    r: ReadHalf<BoxStream>,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    buf: Vec<u8>,
}

/// Runs a Noise_XX handshake over `stream`.
///
/// If `expected_remote` is set, the peer's static key must match it (it comes from the
/// rendezvous server's offer).
pub async fn handshake<S: AsyncStream + 'static>(
    stream: S,
    initiator: bool,
    keys: &DeviceKeys,
    expected_remote: Option<&[u8; 32]>,
) -> Result<SecureChannel> {
    let boxed: BoxStream = Box::new(stream);
    let (mut r, mut w) = tokio::io::split(boxed);
    let builder = snow::Builder::new(NOISE_PARAMS.parse()?).local_private_key(&keys.noise_private);
    let mut hs = if initiator {
        builder.build_initiator()?
    } else {
        builder.build_responder()?
    };
    let mut buf = vec![0u8; NOISE_MAX_MSG];
    let mut payload = vec![0u8; NOISE_MAX_MSG];
    // XX: -> e, <- e ee s es, -> s se
    for step in 0..3 {
        let we_write = (step % 2 == 0) == initiator;
        if we_write {
            let n = hs.write_message(&[], &mut buf)?;
            write_frame(&mut w, &buf[..n]).await?;
            w.flush().await?;
        } else {
            let msg = read_frame(&mut r, NOISE_MAX_MSG).await?;
            hs.read_message(&msg, &mut payload)
                .map_err(|e| anyhow!("noise handshake failed: {e}"))?;
        }
    }
    let remote = hs.get_remote_static().context("peer sent no static key")?;
    let mut remote_static = [0u8; 32];
    remote_static.copy_from_slice(remote);
    if let Some(expected) = expected_remote {
        ensure!(
            &remote_static == expected,
            "peer key does not match the key announced by the server"
        );
    }
    let handshake_hash = hs.get_handshake_hash().to_vec();
    let transport = Arc::new(hs.into_stateless_transport_mode()?);
    Ok(SecureChannel {
        sender: SecureSender {
            w: BufWriter::with_capacity(128 * 1024, w),
            transport: transport.clone(),
            nonce: 0,
            buf: vec![0u8; NOISE_MAX_MSG],
        },
        receiver: SecureReceiver {
            r,
            transport,
            nonce: 0,
            buf: vec![0u8; NOISE_MAX_MSG],
        },
        handshake_hash,
        remote_static,
    })
}

impl SecureSender {
    pub async fn send(&mut self, msg: &SessionMsg) -> Result<()> {
        let body = postcard::to_stdvec(msg)?;
        ensure!(body.len() <= MAX_SESSION_MSG, "session message too large");
        let mut plain = Vec::with_capacity(CHUNK_PAYLOAD + 1);
        let mut chunks = body.chunks(CHUNK_PAYLOAD).peekable();
        while let Some(chunk) = chunks.next() {
            plain.clear();
            plain.push(if chunks.peek().is_none() { 1 } else { 0 });
            plain.extend_from_slice(chunk);
            let n = self
                .transport
                .write_message(self.nonce, &plain, &mut self.buf)?;
            self.nonce += 1;
            write_frame(&mut self.w, &self.buf[..n]).await?;
        }
        self.w.flush().await?;
        Ok(())
    }
}

impl SecureReceiver {
    /// Not cancel-safe: run it in a dedicated task.
    pub async fn recv(&mut self) -> Result<SessionMsg> {
        let mut body = Vec::new();
        loop {
            let frame = read_frame(&mut self.r, NOISE_MAX_MSG).await?;
            let n = self
                .transport
                .read_message(self.nonce, &frame, &mut self.buf)
                .map_err(|e| anyhow!("decrypt failed: {e}"))?;
            self.nonce += 1;
            ensure!(n >= 1, "empty chunk");
            body.extend_from_slice(&self.buf[1..n]);
            ensure!(body.len() <= MAX_SESSION_MSG, "session message too large");
            if self.buf[0] == 1 {
                break;
            }
        }
        Ok(postcard::from_bytes(&body)?)
    }

    /// Reads raw bytes; used only to detect EOF in tests.
    pub async fn read_raw(&mut self, buf: &mut [u8]) -> Result<usize> {
        Ok(self.r.read(buf).await?)
    }
}

// ---------------------------------------------------------------------------
// SPAKE2 password authentication
// ---------------------------------------------------------------------------

pub type SpakeState = Spake2<Ed25519Group>;

const SPAKE_IDENTITY: &[u8] = b"mydesk-auth-v1";
pub const CONTROLLER_CONFIRM: &[u8] = b"mydesk-controller-confirm";
pub const HOST_CONFIRM: &[u8] = b"mydesk-host-confirm";

/// Starts one SPAKE2 exchange per password (or `count` exchanges with the same password).
pub fn spake_start<'a>(
    passwords: impl IntoIterator<Item = &'a str>,
) -> (Vec<SpakeState>, Vec<Vec<u8>>) {
    passwords
        .into_iter()
        .map(|pw| {
            Spake2::<Ed25519Group>::start_symmetric(
                &Password::new(pw.as_bytes()),
                &Identity::new(SPAKE_IDENTITY),
            )
        })
        .unzip()
}

/// Finishes exchanges pairwise; failed slots yield `None`.
pub fn spake_finish(
    states: Vec<SpakeState>,
    peer_msgs: &[Vec<u8>],
) -> Result<Vec<Option<Vec<u8>>>> {
    if states.len() != peer_msgs.len() {
        bail!("SPAKE2 slot count mismatch");
    }
    Ok(states
        .into_iter()
        .zip(peer_msgs)
        .map(|(s, m)| s.finish(m).ok())
        .collect())
}

pub fn auth_mac(key: &[u8], label: &[u8], handshake_hash: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key");
    mac.update(label);
    mac.update(handshake_hash);
    mac.finalize().into_bytes().into()
}

/// Constant-time comparison.
pub fn mac_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{SessionMsg, Tile, TileEncoding, VideoFrame};

    #[tokio::test]
    async fn noise_roundtrip_with_large_message() {
        let a = DeviceKeys::generate();
        let b = DeviceKeys::generate();
        let b_pub = b.noise_public;
        let a_pub = a.noise_public;
        let (s1, s2) = tokio::io::duplex(1 << 20);
        let t = tokio::spawn(async move { handshake(s2, false, &b, Some(&a_pub)).await.unwrap() });
        let mut ca = handshake(s1, true, &a, Some(&b_pub)).await.unwrap();
        let mut cb = t.await.unwrap();
        assert_eq!(ca.handshake_hash, cb.handshake_hash);

        let big = SessionMsg::VideoFrame(VideoFrame {
            seq: 1,
            width: 10,
            height: 10,
            tiles: vec![Tile {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                encoding: TileEncoding::Jpeg,
                data: (0..300_000u32).map(|i| i as u8).collect(),
            }],
        });
        let send = big.clone();
        let t = tokio::spawn(async move {
            ca.sender.send(&send).await.unwrap();
            ca.sender.send(&SessionMsg::Ping { ts: 5 }).await.unwrap();
            ca
        });
        assert_eq!(cb.receiver.recv().await.unwrap(), big);
        assert_eq!(
            cb.receiver.recv().await.unwrap(),
            SessionMsg::Ping { ts: 5 }
        );
        let mut ca = t.await.unwrap();
        cb.sender.send(&SessionMsg::Pong { ts: 5 }).await.unwrap();
        assert_eq!(
            ca.receiver.recv().await.unwrap(),
            SessionMsg::Pong { ts: 5 }
        );
    }

    #[tokio::test]
    async fn unexpected_remote_key_is_rejected() {
        let a = DeviceKeys::generate();
        let b = DeviceKeys::generate();
        let wrong = DeviceKeys::generate().noise_public;
        let (s1, s2) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let _ = handshake(s2, false, &b, None).await;
        });
        assert!(handshake(s1, true, &a, Some(&wrong)).await.is_err());
    }

    #[test]
    fn spake_matching_and_wrong_password() {
        let hh = b"handshake-hash";
        let (cs, cm) = spake_start(["secret", "secret"]);
        let (hs, hm) = spake_start(["other", "secret"]);
        let ck = spake_finish(cs, &hm).unwrap();
        let hk = spake_finish(hs, &cm).unwrap();
        let cmac: Vec<_> = ck
            .iter()
            .map(|k| auth_mac(k.as_ref().unwrap(), CONTROLLER_CONFIRM, hh))
            .collect();
        let hmac: Vec<_> = hk
            .iter()
            .map(|k| auth_mac(k.as_ref().unwrap(), CONTROLLER_CONFIRM, hh))
            .collect();
        assert!(!mac_eq(&cmac[0], &hmac[0]));
        assert!(mac_eq(&cmac[1], &hmac[1]));
        // Different handshake hash (MITM with two Noise sessions) -> mismatch.
        let other = auth_mac(hk[1].as_ref().unwrap(), CONTROLLER_CONFIRM, b"other-hash");
        assert!(!mac_eq(&cmac[1], &other));
    }

    #[test]
    fn keys_roundtrip_and_signature() {
        let k = DeviceKeys::generate();
        let k2 = DeviceKeys::from_bytes(&k.to_bytes()).unwrap();
        assert_eq!(k.noise_public, k2.noise_public);
        let sig = k2.sign(b"data");
        assert!(verify_signature(&k.signing_public(), b"data", &sig));
        assert!(!verify_signature(&k.signing_public(), b"datb", &sig));
    }
}
