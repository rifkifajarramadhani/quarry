//! OpenSSH trust and per-host pins in Quarry's storage directory.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::PathBuf;

use hmac::{Hmac, KeyInit as _, Mac as _};
use russh::keys::ssh_key::known_hosts::{HostPatterns, KnownHosts, Marker};
use russh::keys::{HashAlg, PublicKey};
use sha1::Sha1;
use sha2::{Digest as _, Sha256};

use crate::Error;

pub(crate) struct HostKeys {
    address: String,
    pin: PathBuf,
    approval: Option<String>,
}

impl HostKeys {
    pub(crate) fn new(host: &str, port: u16, pins: PathBuf, approval: Option<String>) -> Self {
        let host = host.to_ascii_lowercase();
        let address = if port == 22 {
            host
        } else {
            format!("[{host}]:{port}")
        };
        let name = hex::encode(Sha256::digest(address.as_bytes()));
        Self {
            address,
            pin: pins.join(name),
            approval,
        }
    }

    pub(crate) fn verify(&self, key: &PublicKey) -> Result<(), Error> {
        let openssh = std::env::home_dir().map(|dir| dir.join(".ssh").join("known_hosts"));
        let mut known = false;
        let mut matched = false;
        if let Some(path) = openssh {
            match fs::read_to_string(path) {
                Ok(text) => {
                    for entry in KnownHosts::new(&text) {
                        let entry = entry.map_err(|_| Error::HostStore)?;
                        if !matches_host(entry.host_patterns(), &self.address) {
                            continue;
                        }
                        known = true;
                        let same_key = entry.public_key().key_data() == key.key_data();
                        if entry.marker() == Some(&Marker::Revoked) && same_key {
                            return Err(Error::HostKeyChanged);
                        }
                        matched |= entry.marker().is_none() && same_key;
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err(Error::HostStore),
            }
        }
        if known && !matched {
            return Err(Error::HostKeyChanged);
        }
        if let Some(pin) = self.read_pin()? {
            return (pin.key_data() == key.key_data())
                .then_some(())
                .ok_or(Error::HostKeyChanged);
        }
        if matched {
            return Ok(());
        }
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        match self.approval.as_deref() {
            None => Err(Error::UntrustedHost(fingerprint)),
            Some(approved) if approved == fingerprint => self.persist(key),
            Some(_) => Err(Error::HostKeyChanged),
        }
    }

    fn read_pin(&self) -> Result<Option<PublicKey>, Error> {
        match fs::read_to_string(&self.pin) {
            Ok(text) => PublicKey::from_openssh(text.trim())
                .map(Some)
                .map_err(|_| Error::HostStore),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Error::HostStore),
        }
    }

    fn persist(&self, key: &PublicKey) -> Result<(), Error> {
        let dir = self.pin.parent().ok_or(Error::HostStore)?;
        fs::create_dir_all(dir).map_err(|_| Error::HostStore)?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| Error::HostStore)?;
        let encoded = key.to_openssh().map_err(|_| Error::HostStore)?;
        writeln!(file, "{encoded}").map_err(|_| Error::HostStore)?;
        file.as_file().sync_all().map_err(|_| Error::HostStore)?;
        match file.persist_noclobber(&self.pin) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                if self
                    .read_pin()?
                    .is_some_and(|pin| pin.key_data() == key.key_data())
                {
                    Ok(())
                } else {
                    Err(Error::HostKeyChanged)
                }
            }
            Err(_) => Err(Error::HostStore),
        }
    }
}

fn matches_host(patterns: &HostPatterns, address: &str) -> bool {
    match patterns {
        HostPatterns::Patterns(patterns) => {
            let mut matched = false;
            for pattern in patterns {
                if let Some(excluded) = pattern.strip_prefix('!') {
                    if wildcard_matches(excluded.as_bytes(), address.as_bytes()) {
                        return false;
                    }
                } else {
                    matched |= wildcard_matches(pattern.as_bytes(), address.as_bytes());
                }
            }
            matched
        }
        HostPatterns::HashedName { salt, hash } => Hmac::<Sha1>::new_from_slice(salt)
            .is_ok_and(|mac| mac.chain_update(address).verify_slice(hash).is_ok()),
    }
}

fn wildcard_matches(mut pattern: &[u8], mut value: &[u8]) -> bool {
    let (mut star, mut retry) = (None, value);
    while let Some((&byte, rest)) = value.split_first() {
        match pattern.split_first() {
            Some((&b'*', tail)) => {
                star = Some(tail);
                retry = value;
                pattern = tail;
            }
            Some((&head, tail)) if head == b'?' || head.eq_ignore_ascii_case(&byte) => {
                pattern = tail;
                value = rest;
            }
            _ => {
                let Some(tail) = star else { return false };
                let Some((_, rest)) = retry.split_first() else {
                    return false;
                };
                retry = rest;
                value = rest;
                pattern = tail;
            }
        }
    }
    pattern.iter().all(|byte| *byte == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honors_wildcards_and_negated_hosts() {
        let patterns =
            HostPatterns::Patterns(vec!["*.example.test".into(), "!bad.example.test".into()]);
        assert!(matches_host(&patterns, "db.example.test"));
        assert!(!matches_host(&patterns, "bad.example.test"));
        assert!(!matches_host(&patterns, "example.test"));
    }
}
