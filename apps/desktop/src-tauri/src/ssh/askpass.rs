//! A short-lived OpenSSH askpass helper. The helper is the Desktop executable
//! in a non-UI mode; OpenSSH starts it with its own prompt as argv[1].
//! Only the owning attempt can answer via the private, token-authenticated
//! loopback relay. The reply is never an argument, environment value or file.

use std::io::{Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const ENDPOINT_ENV: &str = "SVODE_SSH_ASKPASS_ENDPOINT";
pub(super) const TOKEN_ENV: &str = "SVODE_SSH_ASKPASS_TOKEN";
const MAX_REQUEST: usize = 32 * 1024;
pub(super) const MAX_REPLY: usize = 16 * 1024;

#[derive(Deserialize, Serialize)]
struct Request {
    token: String,
    text: String,
    kind: PromptKind,
}

#[derive(Debug, Copy, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PromptKind {
    Secret,
    Confirm,
    Notice,
}

pub(super) struct Prompt {
    pub text: String,
    pub kind: PromptKind,
}

pub(super) async fn read_prompt(
    socket: &mut (impl AsyncRead + Unpin),
    token: &str,
) -> std::io::Result<Option<Prompt>> {
    let request = tokio::time::timeout(Duration::from_secs(2), async {
        let len = socket.read_u32().await? as usize;
        if len > MAX_REQUEST {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; len];
        socket.read_exact(&mut bytes).await?;
        serde_json::from_slice::<Request>(&bytes).map_err(std::io::Error::other)
    })
    .await
    .map_err(std::io::Error::other)??;
    if request.token != token || request.text.is_empty() {
        return Ok(None);
    }
    Ok(Some(Prompt {
        text: request.text,
        kind: request.kind,
    }))
}

pub(super) async fn reply(
    socket: &mut (impl AsyncWrite + Unpin),
    answer: String,
) -> std::io::Result<()> {
    socket.write_all(answer.as_bytes()).await?;
    socket.shutdown().await
}

/// Returns None for a normal application launch. An incomplete or invalid
/// helper environment fails without falling through into the application.
pub fn run_if_requested() -> Option<i32> {
    let endpoint = std::env::var_os(ENDPOINT_ENV)?;
    let result = (|| -> Option<()> {
        let endpoint: std::net::SocketAddr = endpoint.to_str()?.parse().ok()?;
        let token = std::env::var(TOKEN_ENV).ok()?;
        let text = std::env::args_os().nth(1)?.to_string_lossy().into_owned();
        let kind = match std::env::var("SSH_ASKPASS_PROMPT").as_deref() {
            Ok("confirm") => PromptKind::Confirm,
            Ok("none") => PromptKind::Notice,
            _ => PromptKind::Secret,
        };
        let answer = query(endpoint, Request { token, text, kind })?;
        std::io::stdout().lock().write_all(&answer).ok()?;
        Some(())
    })();
    Some(if result.is_some() { 0 } else { 1 })
}

fn query(endpoint: std::net::SocketAddr, request: Request) -> Option<Vec<u8>> {
    if !endpoint.ip().is_loopback() {
        return None;
    }
    let encoded = serde_json::to_vec(&request).ok()?;
    if encoded.len() > MAX_REQUEST {
        return None;
    }
    let mut socket =
        std::net::TcpStream::connect_timeout(&endpoint, Duration::from_secs(2)).ok()?;
    socket
        .set_read_timeout(Some(Duration::from_secs(300)))
        .ok()?;
    socket
        .write_all(&(encoded.len() as u32).to_be_bytes())
        .ok()?;
    socket.write_all(&encoded).ok()?;
    let mut answer = Vec::new();
    socket
        .take((MAX_REPLY + 1) as u64)
        .read_to_end(&mut answer)
        .ok()?;
    // EOF without data is cancellation. An empty answer is represented
    // by a single newline; the transport never otherwise adds content.
    if answer.is_empty() || answer.len() > MAX_REPLY || !answer.ends_with(b"\n") {
        return None;
    }
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn the_helper_round_trips_and_cancellation_closes_the_loopback_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        for cancel in [false, true] {
            let helper = tokio::task::spawn_blocking(move || {
                query(
                    endpoint,
                    Request {
                        token: "attempt-key".to_owned(),
                        text: "Password:".to_owned(),
                        kind: PromptKind::Secret,
                    },
                )
            });
            let (mut socket, _) = listener.accept().await.unwrap();
            let prompt = read_prompt(&mut socket, "attempt-key")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(prompt.kind, PromptKind::Secret);
            assert_eq!(prompt.text, "Password:");
            if !cancel {
                reply(&mut socket, "fixture-credential\n".to_owned())
                    .await
                    .unwrap();
            }
            drop(socket);
            let answer = helper.await.unwrap();
            if cancel {
                assert!(answer.is_none());
            } else {
                assert_eq!(answer.unwrap(), b"fixture-credential\n");
            }
        }
    }

    #[tokio::test]
    async fn relay_authenticates_prompt_and_returns_only_the_reply() {
        for token in ["wrong", "attempt-token"] {
            let (mut stream, mut socket) = duplex(64 * 1024);
            let client = tokio::spawn(async move {
                let request = serde_json::to_vec(&Request {
                    token: token.to_string(),
                    text: "host key SHA256:fixture".to_string(),
                    kind: PromptKind::Confirm,
                })
                .unwrap();
                stream.write_u32(request.len() as u32).await.unwrap();
                stream.write_all(&request).await.unwrap();
                let mut answer = Vec::new();
                stream.read_to_end(&mut answer).await.unwrap();
                answer
            });
            let prompt = read_prompt(&mut socket, "attempt-token").await.unwrap();
            if token == "attempt-token" {
                let prompt = prompt.unwrap();
                assert_eq!(prompt.kind, PromptKind::Confirm);
                assert_eq!(prompt.text, "host key SHA256:fixture");
                reply(&mut socket, "yes\n".to_owned()).await.unwrap();
                assert_eq!(client.await.unwrap(), b"yes\n");
            } else {
                assert!(prompt.is_none());
                drop(socket);
                assert!(client.await.unwrap().is_empty());
            }
        }
    }
}
