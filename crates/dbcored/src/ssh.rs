//! Adapts the SSH profile and tunnel errors at the protocol boundary.

use std::path::PathBuf;

use dbcore_domain::{ConnectConfig, SecretString};
use dbcore_protocol::{ErrorCode, SshAuthentication, SshSettings, rpc_codes};
use dbcore_tunnel::{Authentication, Config, Error, Tunnel};

use crate::rpc::RpcError;

pub async fn open(
    config: &mut ConnectConfig,
    ssh: SshSettings,
    secret: Option<SecretString>,
    approved_fingerprint: Option<String>,
    known_hosts: Option<PathBuf>,
) -> Result<Tunnel, RpcError> {
    let (ConnectConfig::Postgres(network) | ConnectConfig::Mysql(network)) = config else {
        return Err(RpcError::invalid_params(
            "SSH tunnels require a network database",
        ));
    };
    let auth = match ssh.authentication {
        SshAuthentication::Password => Authentication::Password(secret.ok_or_else(|| {
            RpcError::new(
                rpc_codes::SERVER_ERROR,
                ErrorCode::AuthFailed,
                "SSH password is missing",
            )
        })?),
        SshAuthentication::PrivateKey => Authentication::PrivateKey {
            path: ssh
                .private_key_path
                .ok_or_else(|| RpcError::invalid_params("SSH key path is missing"))?
                .into(),
            passphrase: secret,
        },
        SshAuthentication::Agent => Authentication::Agent,
    };
    let tunnel = Tunnel::open(
        Config {
            host: ssh.host,
            port: ssh.port,
            user: ssh.user,
            auth,
            known_hosts: known_hosts
                .ok_or_else(|| RpcError::invalid_params("SSH requires a core storage path"))?,
            approved_fingerprint,
        },
        network.host.trim_matches(['[', ']']).to_owned(),
        network.port,
    )
    .await
    .map_err(map_error)?;
    network.forward_address = Some(tunnel.address());
    Ok(tunnel)
}

fn map_error(error: Error) -> RpcError {
    let code = match error {
        Error::Network | Error::HostStore => ErrorCode::Network,
        Error::AuthFailed => ErrorCode::AuthFailed,
        Error::HostKeyChanged => ErrorCode::SshHostKeyChanged,
        Error::UntrustedHost(_) => ErrorCode::SshHostUntrusted,
    };
    let mut response = RpcError::new(rpc_codes::SERVER_ERROR, code, error.to_string());
    if let Error::UntrustedHost(fingerprint) = error {
        response.data.ssh_fingerprint = Some(fingerprint);
    }
    response
}
