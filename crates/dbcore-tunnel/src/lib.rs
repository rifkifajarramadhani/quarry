//! SSH local forwarding on the machine running the workspace extension host.

mod host_keys;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::agent::client::AgentClient;
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use secrecy::{ExposeSecret, SecretString};
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use host_keys::HostKeys;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CHANNELS: usize = 32;

#[derive(Debug)]
pub enum Authentication {
    Password(SecretString),
    PrivateKey {
        path: PathBuf,
        passphrase: Option<SecretString>,
    },
    Agent,
}

#[derive(Debug)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: Authentication,
    pub known_hosts: PathBuf,
    pub approved_fingerprint: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not establish or maintain the SSH tunnel")]
    Network,
    #[error("SSH authentication failed")]
    AuthFailed,
    #[error("the SSH host key does not match the trusted key or was revoked")]
    HostKeyChanged,
    #[error("could not read or save SSH host trust")]
    HostStore,
    #[error("the SSH host key needs approval")]
    UntrustedHost(String),
}

#[derive(Debug)]
pub struct Tunnel {
    address: SocketAddr,
    forward: JoinHandle<()>,
    ended: watch::Receiver<()>,
}

impl Tunnel {
    pub async fn open(
        config: Config,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, Error> {
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            Self::establish(config, target_host, target_port),
        )
        .await
        .map_err(|_| Error::Network)?
    }

    async fn establish(
        config: Config,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, Error> {
        let host = config.host.trim_matches(['[', ']']);
        if host.is_empty()
            || config.port == 0
            || config.user.is_empty()
            || target_host.is_empty()
            || target_host.starts_with('/')
            || target_port == 0
        {
            return Err(Error::Network);
        }

        let error = Arc::new(Mutex::new(None));
        let handler = VerifyHost {
            known: Arc::new(HostKeys::new(
                host,
                config.port,
                config.known_hosts,
                config.approved_fingerprint,
            )),
            error: error.clone(),
        };
        let settings = client::Config {
            keepalive_interval: Some(Duration::from_secs(10)),
            keepalive_max: 2,
            ..client::Config::default()
        };
        let mut session = client::connect(Arc::new(settings), (host, config.port), handler)
            .await
            .map_err(|_| {
                error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .unwrap_or(Error::Network)
            })?;
        authenticate(&mut session, config.user, config.auth).await?;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Error::Network)?;
        let address = listener.local_addr().map_err(|_| Error::Network)?;
        let (lifetime, ended) = watch::channel(());
        let forward = tokio::spawn(async move {
            forward(listener, session, target_host, target_port).await;
            drop(lifetime);
        });
        Ok(Self {
            address,
            forward,
            ended,
        })
    }

    /// The sender is dropped when the SSH listener stops, including on abort.
    #[must_use]
    pub fn close_listener(&self) -> watch::Receiver<()> {
        self.ended.clone()
    }

    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.forward.abort();
    }
}

struct VerifyHost {
    known: Arc<HostKeys>,
    error: Arc<Mutex<Option<Error>>>,
}

impl client::Handler for VerifyHost {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let (known, key) = (self.known.clone(), key.clone());
        let result = tokio::task::spawn_blocking(move || known.verify(&key))
            .await
            .unwrap_or(Err(Error::HostStore));
        match result {
            Ok(()) => Ok(true),
            Err(error) => {
                *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                Ok(false)
            }
        }
    }
}

async fn authenticate(
    session: &mut Handle<VerifyHost>,
    user: String,
    auth: Authentication,
) -> Result<(), Error> {
    let result = match auth {
        Authentication::Password(password) => {
            session
                .authenticate_password(user, password.expose_secret())
                .await
        }
        Authentication::PrivateKey { path, passphrase } => {
            let key = tokio::task::spawn_blocking(move || {
                load_secret_key(path, passphrase.as_ref().map(ExposeSecret::expose_secret))
            })
            .await
            .map_err(|_| Error::AuthFailed)?
            .map_err(|_| Error::AuthFailed)?;
            let hash = session
                .best_supported_rsa_hash()
                .await
                .map_err(|_| Error::Network)?
                .flatten();
            session
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
        }
        Authentication::Agent => return authenticate_agent(session, user).await,
    };
    if result.map_err(|_| Error::Network)?.success() {
        Ok(())
    } else {
        Err(Error::AuthFailed)
    }
}

async fn authenticate_agent(session: &mut Handle<VerifyHost>, user: String) -> Result<(), Error> {
    #[cfg(unix)]
    let agent = AgentClient::connect_env().await;
    #[cfg(windows)]
    let agent = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await;
    let mut agent = agent.map_err(|_| Error::AuthFailed)?;
    if let Some(binding) = session.agent_session_binding() {
        // Older agents may not support session binding. Identities that require
        // it still enforce their own restrictions before signing.
        let _ = agent.bind_session(binding, false).await;
    }
    let identities = agent
        .request_identities()
        .await
        .map_err(|_| Error::AuthFailed)?;
    let hash = session
        .best_supported_rsa_hash()
        .await
        .map_err(|_| Error::Network)?
        .flatten();
    for identity in identities {
        if session
            .authenticate_publickey_with(
                &user,
                identity.public_key().into_owned(),
                hash,
                &mut agent,
            )
            .await
            .is_ok_and(|result| result.success())
        {
            return Ok(());
        }
        if session.is_closed() {
            return Err(Error::Network);
        }
    }
    Err(Error::AuthFailed)
}

async fn forward(listener: TcpListener, session: Handle<VerifyHost>, host: String, port: u16) {
    let session = Arc::new(session);
    let mut channels = JoinSet::new();
    let mut health = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = health.tick() => {
                if session.is_closed() {
                    break;
                }
            }
            _ = channels.join_next(), if !channels.is_empty() => {}
            incoming = listener.accept(), if channels.len() < MAX_CHANNELS => {
                let Ok((mut stream, peer)) = incoming else { break };
                let (session, host) = (session.clone(), host.clone());
                channels.spawn(async move {
                    if let Ok(Ok(channel)) = tokio::time::timeout(CONNECT_TIMEOUT,
                        session.channel_open_direct_tcpip(host, u32::from(port), peer.ip().to_string(), u32::from(peer.port()))
                    ).await {
                        let _ = copy_bidirectional(&mut stream, &mut channel.into_stream()).await;
                    }
                });
            }
        }
    }
}
