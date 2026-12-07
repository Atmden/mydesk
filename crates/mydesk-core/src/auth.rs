//! Session authentication inside the Noise channel.
//!
//! Password mode: the host offers one SPAKE2 slot per configured password (one-time and
//! permanent). The controller runs every slot with the entered password; both sides then
//! exchange HMAC confirmations bound to the Noise handshake hash.
//!
//! Interactive mode: no password, the user at the host accepts or rejects the request.
//!
//! Trusted peers (the host's whitelist of controller IDs) connect without a password and
//! without confirmation. The host advertises this as `interactive`, so controllers that
//! know nothing about whitelists simply take the no-password path.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Result};
use mydesk_proto::crypto::{
    auth_mac, mac_eq, spake_finish, spake_start, SecureReceiver, SecureSender, CONTROLLER_CONFIRM,
    HOST_CONFIRM,
};
use mydesk_proto::messages::SessionMsg;
use tokio::time::timeout;

const AUTH_STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// Time the host user has to accept an interactive request.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Asks the local user whether to accept an incoming connection.
pub trait Approver: Send + Sync {
    /// Whether someone is there to answer.
    fn available(&self) -> bool;
    fn approve(&self, peer_id: String, peer_name: String) -> BoxFuture<bool>;
}

/// Nobody to ask: interactive requests are rejected.
pub struct NoApprover;

impl Approver for NoApprover {
    fn available(&self) -> bool {
        false
    }

    fn approve(&self, _: String, _: String) -> BoxFuture<bool> {
        Box::pin(async { false })
    }
}

pub trait PasswordSource: Send + Sync {
    /// Currently valid passwords (empty strings are ignored).
    fn passwords(&self) -> Vec<String>;

    /// Whether `peer_id` may connect without a password (whitelist).
    fn trusted(&self, _peer_id: &str) -> bool {
        false
    }
}

impl PasswordSource for Vec<String> {
    fn passwords(&self) -> Vec<String> {
        self.clone()
    }
}

/// Global brute-force limiter for password attempts.
#[derive(Default)]
pub struct AuthLimiter {
    failures: Mutex<VecDeque<Instant>>,
}

impl AuthLimiter {
    fn blocked(&self) -> bool {
        let mut f = self.failures.lock().unwrap();
        let now = Instant::now();
        while f
            .front()
            .is_some_and(|t| now.duration_since(*t) > FAILURE_WINDOW)
        {
            f.pop_front();
        }
        f.len() >= MAX_FAILURES
    }

    fn failure(&self) {
        self.failures.lock().unwrap().push_back(Instant::now());
    }
}

pub struct AuthedPeer {
    pub name: String,
}

async fn recv(rx: &mut SecureReceiver, limit: Duration) -> Result<SessionMsg> {
    match timeout(limit, rx.recv()).await {
        Ok(r) => r,
        Err(_) => bail!("таймаут аутентификации"),
    }
}

async fn reject(tx: &mut SecureSender, message: &str) -> Result<()> {
    tx.send(&SessionMsg::AuthResult {
        ok: false,
        mac: None,
        message: message.into(),
    })
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn authenticate_host(
    tx: &mut SecureSender,
    rx: &mut SecureReceiver,
    handshake_hash: &[u8],
    host_name: &str,
    peer_id: &str,
    passwords: Vec<String>,
    trusted: bool,
    approver: &dyn Approver,
    limiter: &AuthLimiter,
) -> Result<AuthedPeer> {
    let passwords: Vec<String> = passwords.into_iter().filter(|p| !p.is_empty()).collect();
    if !trusted && limiter.blocked() {
        let msg = "Слишком много неудачных попыток, повторите через минуту";
        reject(tx, msg).await?;
        bail!(msg);
    }
    let interactive = trusted || approver.available();
    tx.send(&SessionMsg::AuthChallenge {
        host_name: host_name.into(),
        password_slots: passwords.len() as u8,
        interactive,
    })
    .await?;
    let SessionMsg::AuthRequest {
        controller_name,
        spake,
        ..
    } = recv(rx, AUTH_STEP_TIMEOUT).await?
    else {
        bail!("expected AuthRequest");
    };

    if spake.is_empty() {
        if !interactive {
            let msg = "Требуется пароль";
            reject(tx, msg).await?;
            bail!(msg);
        }
        let accepted = trusted
            || timeout(
                APPROVAL_TIMEOUT,
                approver.approve(peer_id.to_string(), controller_name.clone()),
            )
            .await
            .unwrap_or(false);
        if !accepted {
            let msg = "Подключение отклонено";
            reject(tx, msg).await?;
            bail!(msg);
        }
        tx.send(&SessionMsg::AuthResult {
            ok: true,
            mac: None,
            message: String::new(),
        })
        .await?;
        return Ok(AuthedPeer {
            name: controller_name,
        });
    }

    if spake.len() != passwords.len() {
        reject(tx, "Неверный запрос аутентификации").await?;
        bail!("slot count mismatch");
    }
    let (states, msgs) = spake_start(passwords.iter().map(String::as_str));
    tx.send(&SessionMsg::AuthSpake { spake: msgs }).await?;
    let keys = spake_finish(states, &spake)?;
    let SessionMsg::AuthConfirm { macs } = recv(rx, AUTH_STEP_TIMEOUT).await? else {
        bail!("expected AuthConfirm");
    };
    let matched = keys.iter().zip(&macs).find_map(|(k, m)| {
        let k = k.as_ref()?;
        mac_eq(&auth_mac(k, CONTROLLER_CONFIRM, handshake_hash), m).then_some(k)
    });
    let Some(key) = matched else {
        limiter.failure();
        let msg = "Неверный пароль";
        reject(tx, msg).await?;
        bail!(msg);
    };
    tx.send(&SessionMsg::AuthResult {
        ok: true,
        mac: Some(auth_mac(key, HOST_CONFIRM, handshake_hash)),
        message: String::new(),
    })
    .await?;
    Ok(AuthedPeer {
        name: controller_name,
    })
}

/// Returns the host's name.
pub async fn authenticate_controller(
    tx: &mut SecureSender,
    rx: &mut SecureReceiver,
    handshake_hash: &[u8],
    my_id: &str,
    my_name: &str,
    password: Option<&str>,
) -> Result<String> {
    let (host_name, slots, interactive) = match recv(rx, AUTH_STEP_TIMEOUT).await? {
        SessionMsg::AuthChallenge {
            host_name,
            password_slots,
            interactive,
        } => (host_name, password_slots as usize, interactive),
        SessionMsg::AuthResult { message, .. } => bail!(message),
        _ => bail!("expected AuthChallenge"),
    };
    let password = password.filter(|p| !p.is_empty());

    match password {
        Some(pw) if slots > 0 => {
            let (states, msgs) = spake_start(std::iter::repeat_n(pw, slots));
            tx.send(&SessionMsg::AuthRequest {
                controller_id: my_id.into(),
                controller_name: my_name.into(),
                spake: msgs,
            })
            .await?;
            let host_msgs = match recv(rx, AUTH_STEP_TIMEOUT).await? {
                SessionMsg::AuthSpake { spake } => spake,
                SessionMsg::AuthResult { message, .. } => bail!(message),
                _ => bail!("expected AuthSpake"),
            };
            ensure!(host_msgs.len() == slots, "slot count mismatch");
            let keys = spake_finish(states, &host_msgs)?;
            let macs = keys
                .iter()
                .map(|k| {
                    k.as_ref()
                        .map(|k| auth_mac(k, CONTROLLER_CONFIRM, handshake_hash))
                        .unwrap_or([0; 32])
                })
                .collect();
            tx.send(&SessionMsg::AuthConfirm { macs }).await?;
            let SessionMsg::AuthResult { ok, mac, message } = recv(rx, AUTH_STEP_TIMEOUT).await?
            else {
                bail!("expected AuthResult");
            };
            if !ok {
                bail!(message);
            }
            let mac = mac.ok_or_else(|| anyhow::anyhow!("хост не подтвердил пароль"))?;
            let proven = keys
                .iter()
                .flatten()
                .any(|k| mac_eq(&auth_mac(k, HOST_CONFIRM, handshake_hash), &mac));
            ensure!(proven, "хост не смог подтвердить пароль — возможна подмена");
        }
        _ => {
            if !interactive {
                if slots > 0 {
                    bail!("Введите пароль удалённого компьютера");
                }
                bail!("На удалённом компьютере некому подтвердить подключение и не задан пароль");
            }
            tx.send(&SessionMsg::AuthRequest {
                controller_id: my_id.into(),
                controller_name: my_name.into(),
                spake: Vec::new(),
            })
            .await?;
            let SessionMsg::AuthResult { ok, message, .. } =
                recv(rx, APPROVAL_TIMEOUT + Duration::from_secs(10)).await?
            else {
                bail!("expected AuthResult");
            };
            if !ok {
                bail!(message);
            }
        }
    }
    Ok(host_name)
}
