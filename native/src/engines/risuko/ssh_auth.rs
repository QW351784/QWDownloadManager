//! 逐行移植自 Risuko `crates/risuko-engine/src/engine/ssh_auth.rs`
//! （commit 5e2c66c，MIT）。保留 RSA SHA-2 协商超时、公钥优先/密码回退语义。

use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg};

use super::ssh_known_hosts::TofuHandler;

const RSA_HASH_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(dead_code)]
pub(crate) async fn authenticate(
    session: &mut client::Handle<TofuHandler>,
    user: &str,
    key: Option<PrivateKey>,
    password: Option<&str>,
) -> Result<bool, String> {
    if let Some(key) = key {
        // RSA keys need rsa-sha2-* since OpenSSH 8.8 rejects ssh-rsa (SHA-1)
        let hash_alg = if key.algorithm().is_rsa() {
            tokio::time::timeout(RSA_HASH_TIMEOUT, session.best_supported_rsa_hash())
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten()
                .flatten()
        } else {
            None
        };
        let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
        match session.authenticate_publickey(user, key_with_alg).await {
            Ok(auth) if auth.success() => {
                eprintln!("SSH key authentication successful");
                return Ok(true);
            }
            Ok(_) => eprintln!("SSH key authentication rejected by server"),
            Err(e) => eprintln!("SSH key authentication error: {e}"),
        }
    }

    if let Some(pass) = password {
        match session.authenticate_password(user, pass).await {
            Ok(auth) if auth.success() => {
                eprintln!("SSH password authentication successful");
                return Ok(true);
            }
            Ok(_) => eprintln!("SSH password authentication rejected"),
            Err(e) => eprintln!("SSH password authentication error: {e}"),
        }
    }
    Ok(false)
}
