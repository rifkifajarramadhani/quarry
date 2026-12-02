//! Opt-in end-to-end forwarding against a disposable OpenSSH server.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use dbcore_tunnel::{Authentication, Config, Error, Tunnel};
use secrecy::SecretString;
use testcontainers::{
    GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

const PASSWORD: &str = "test-only-ssh-password";
const PASSPHRASE: &str = "test-only-ssh-passphrase";

fn config(port: u16, known_hosts: PathBuf, auth: Authentication) -> Config {
    Config {
        host: "127.0.0.1".into(),
        port,
        user: "quarry".into(),
        auth,
        known_hosts,
        approved_fingerprint: None,
    }
}

fn password() -> Authentication {
    Authentication::Password(SecretString::from(PASSWORD))
}

async fn connect(config: Config) -> Result<Tunnel, Error> {
    Tunnel::open(config, "127.0.0.1".into(), 22).await
}

async fn wire_banner(tunnel: &Tunnel) -> TcpStream {
    let mut connection = TcpStream::connect(tunnel.address())
        .await
        .expect("forward accepts connections");
    let mut hello = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(3), connection.read_exact(&mut hello))
        .await
        .expect("SSH banner within deadline")
        .expect("read SSH banner");
    assert_eq!(&hello, b"SSH-");
    connection
}

fn key(path: &Path, passphrase: &str) {
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", passphrase, "-f"])
            .arg(path)
            .status()
            .expect("ssh-keygen")
            .success()
    );
}

struct Agent(Child);
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "requires Docker, ssh-keygen, ssh-agent and ssh-add"]
async fn openssh_forwarding_and_trust() {
    let dir = tempfile::tempdir().expect("fixture directory");
    let private = dir.path().join("key");
    let agent_key = dir.path().join("agent-key");
    let pins = dir.path().join("known_hosts");
    key(&private, PASSPHRASE);
    key(&agent_key, "");
    let mut authorized = std::fs::read(dir.path().join("key.pub")).expect("public key");
    authorized.extend(std::fs::read(dir.path().join("agent-key.pub")).expect("agent public key"));
    // Docker may allocate a different published port on restart unless it is fixed.
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("choose a fixture port")
        .local_addr()
        .expect("fixture address")
        .port();
    let container = GenericImage::new("alpine", "3.23")
        .with_exposed_port(22.tcp())
        .with_entrypoint("/bin/sh")
        .with_wait_for(WaitFor::message_on_stderr("Server listening on 0.0.0.0"))
        .with_mapped_port(port, 22.tcp())
        .with_copy_to("/tmp/authorized", authorized)
        .with_cmd(["-ec", "          apk add --no-cache openssh-server openssh-keygen >/dev/null;           id quarry >/dev/null 2>&1 || adduser -D -s /bin/sh quarry;           echo 'quarry:test-only-ssh-password' | chpasswd;           install -d -m 700 -o quarry -g quarry /home/quarry/.ssh;           install -m 600 -o quarry -g quarry /tmp/authorized /home/quarry/.ssh/authorized_keys;           ssh-keygen -A;           exec /usr/sbin/sshd -D -e -o PasswordAuthentication=yes -o AllowTcpForwarding=local"])
        .start().await.expect("OpenSSH fixture");
    assert_eq!(
        container.get_host_port_ipv4(22).await.expect("mapped port"),
        port
    );
    let Err(Error::UntrustedHost(fingerprint)) =
        connect(config(port, pins.clone(), password())).await
    else {
        panic!("unknown key must be rejected");
    };
    let mut changed = config(port, pins.clone(), password());
    changed.approved_fingerprint = Some(format!("{fingerprint}changed"));
    assert!(matches!(connect(changed).await, Err(Error::HostKeyChanged)));
    let mut approved = config(port, pins.clone(), password());
    approved.approved_fingerprint = Some(fingerprint);
    let tunnel = connect(approved).await.expect("approved host and password");
    let mut forwarded = wire_banner(&tunnel).await;
    assert!(matches!(
        connect(config(
            port,
            pins.clone(),
            Authentication::Password(SecretString::from("wrong"))
        ))
        .await,
        Err(Error::AuthFailed)
    ));
    let tunnel_key = connect(config(
        port,
        pins.clone(),
        Authentication::PrivateKey {
            path: private,
            passphrase: Some(SecretString::from(PASSPHRASE)),
        },
    ))
    .await
    .expect("encrypted private key");
    wire_banner(&tunnel_key).await;

    let agent_dir = tempfile::Builder::new()
        .prefix("quarry-agent")
        .tempdir_in("/tmp")
        .expect("agent dir");
    let socket = agent_dir.path().join("s");
    let _agent = Agent(
        Command::new("ssh-agent")
            .args(["-D", "-a"])
            .arg(&socket)
            .stdout(Stdio::null())
            .spawn()
            .expect("run agent"),
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("agent ready");
    assert!(
        Command::new("ssh-add")
            .arg(&agent_key)
            .env("SSH_AUTH_SOCK", &socket)
            .status()
            .expect("add key")
            .success()
    );
    assert!(
        Command::new(std::env::current_exe().expect("test executable"))
            .args(["--ignored", "--exact", "openssh_agent_child"])
            .env("QUARRY_OPENSSH_TEST_PORT", port.to_string())
            .env("QUARRY_OPENSSH_TEST_PINS", &pins)
            .env("SSH_AUTH_SOCK", &socket)
            .status()
            .expect("run agent client")
            .success()
    );

    let mut closed = tunnel.close_listener();
    container
        .stop_with_timeout(Some(0))
        .await
        .expect("drop the remote tunnel");
    tokio::time::timeout(Duration::from_secs(5), closed.changed())
        .await
        .expect("forward closes after transport loss")
        .expect_err("forward task dropped sender");
    let _ = forwarded.shutdown().await;
    assert!(
        TcpStream::connect(tunnel.address()).await.is_err(),
        "listener released"
    );
    container.start().await.expect("restart same bastion");
    let recovered = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match connect(config(port, pins.clone(), password())).await {
                Err(Error::Network) => tokio::time::sleep(Duration::from_millis(100)).await,
                result => break result,
            }
        }
    })
    .await
    .expect("restarted server ready")
    .expect("explicit reconnect uses pinned key");
    wire_banner(&recovered).await;
}

#[tokio::test]
#[ignore = "child process of openssh_forwarding_and_trust"]
async fn openssh_agent_child() {
    let (Ok(port), Some(pins)) = (
        std::env::var("QUARRY_OPENSSH_TEST_PORT"),
        std::env::var_os("QUARRY_OPENSSH_TEST_PINS"),
    ) else {
        return;
    };
    let tunnel = connect(config(
        port.parse().expect("mapped port"),
        pins.into(),
        Authentication::Agent,
    ))
    .await
    .expect("authenticate with agent");
    wire_banner(&tunnel).await;
}
