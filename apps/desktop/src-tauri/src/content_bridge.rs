//! Client-only address bridge. The remote source stays on its issued byte
//! channel. Embedded sources use exactly the same source owner and checks.
use svode_runtime::{
    RuntimeError,
    content_source::{
        ContentSourceState,
        range::{RangeFailure, ReadWindow, response_window},
    },
};
use tauri::{
    AppHandle, Manager, UriSchemeResponder,
    http::{Method, Request, Response, StatusCode},
};
use tokio::io::AsyncReadExt;

pub(crate) fn handle(
    app: AppHandle,
    label: String,
    request: Request<Vec<u8>>,
    responder: UriSchemeResponder,
) {
    tauri::async_runtime::spawn(async move {
        let result = read(&app, &label, &request).await;
        let mut reply = response(result);
        if request.method() == Method::HEAD {
            reply.body_mut().clear();
        }
        responder.respond(reply);
    });
}

fn response(result: Result<(String, ReadWindow, Vec<u8>), RuntimeError>) -> Response<Vec<u8>> {
    match result {
        Ok((mime, window, bytes)) => {
            let mut response = Response::builder()
                .status(if window.partial {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                })
                .header("Content-Type", mime)
                .header("Content-Length", window.length)
                .header("Cache-Control", "no-store")
                .header("Access-Control-Allow-Origin", "*")
                .header("X-Content-Type-Options", "nosniff")
                .header(
                    "Content-Security-Policy",
                    "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                );
            if window.playback {
                response = response.header("Accept-Ranges", "bytes");
            }
            if window.partial {
                response = response.header(
                    "Content-Range",
                    format!(
                        "bytes {}-{}/{}",
                        window.offset,
                        window.offset + window.length - 1,
                        window.total
                    ),
                );
            }
            response.body(bytes).unwrap()
        }
        Err(error) => {
            let mut response = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("Access-Control-Allow-Origin", "*")
                .header("Cache-Control", "no-store")
                .header("Content-Type", "application/json");
            if let RuntimeError::Operation { code, evidence } = &error
                && code == "content_source"
            {
                match evidence["reason"].as_str() {
                    Some("range_not_satisfiable") => {
                        if let Some(total) = evidence["sizeBytes"].as_u64() {
                            response = response
                                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                                .header("Content-Range", format!("bytes */{total}"))
                                .header("Accept-Ranges", "bytes");
                        }
                    }
                    Some("full_response_too_large") => {
                        response = response
                            .status(StatusCode::PAYLOAD_TOO_LARGE)
                            .header("Accept-Ranges", "bytes");
                    }
                    _ => {}
                }
            }
            response
                .body(serde_json::to_vec(&error).unwrap_or_default())
                .unwrap()
        }
    }
}

async fn read(
    app: &AppHandle,
    label: &str,
    request: &Request<Vec<u8>>,
) -> Result<(String, ReadWindow, Vec<u8>), RuntimeError> {
    let token = request.uri().path().trim_start_matches('/');
    if token.len() != 64
        || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(*request.method(), Method::GET | Method::HEAD)
    {
        return Err(RuntimeError::AddressDenied);
    }
    let window = app
        .get_webview_window(label)
        .ok_or(RuntimeError::AddressDenied)?;
    let head = *request.method() == Method::HEAD;
    let range = request
        .headers()
        .get("Range")
        .map(|value| value.to_str().unwrap_or(""));
    let sources = app.state::<ContentSourceState>();
    let epoch = sources.epoch(label);
    let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
    if let Some(binding) = routes.session_content.get(label, token)? {
        return binding.read(app, head, range).await;
    }
    if let Some(route) = routes.window(window.label()) {
        let result = route.read_content(token, head, range).await;
        if !routes.current(window.label(), &route) || sources.epoch(label) != epoch {
            return Err(RuntimeError::RuntimeRestarted);
        }
        return result;
    }
    if !routes.allows_embedded_content(label) {
        return Err(RuntimeError::AddressDenied);
    }
    let binding = app.state::<crate::app_windows::AppWindowState>();
    let embedded = app.state::<crate::runtime::identity::EmbeddedHost>();
    let host = embedded
        .get()
        .await
        .map_err(|_| RuntimeError::RuntimeUnavailable)?;
    let project = binding
        .bound_content_project(host, window.label())
        .ok_or(RuntimeError::AddressDenied)?;
    let source = sources;
    let result = read_embedded(&source, label, &project, token, head, range).await;
    // A completed read is not permission to return bytes to a window that
    // has since retargeted, lost its binding or revoked the consumer.
    if routes.window(window.label()).is_some()
        || source.epoch(label) != epoch
        || !binding.admits_content_project(host, window.label(), &project)
    {
        return Err(RuntimeError::AddressDenied);
    }
    source.validate(label, &project, token)?;
    if routes.window(window.label()).is_some()
        || source.epoch(label) != epoch
        || !binding.admits_content_project(host, window.label(), &project)
    {
        return Err(RuntimeError::AddressDenied);
    }
    result
}

/// The same bounded local byte delivery for an ordinary or session-owned
/// capability. The caller must separately fence its exact window/lease.
pub(crate) async fn read_embedded(
    source: &ContentSourceState,
    consumer: &str,
    project: &std::path::Path,
    token: &str,
    head: bool,
    range: Option<&str>,
) -> Result<(String, ReadWindow, Vec<u8>), RuntimeError> {
    let result = async {
        let facts = source.metadata(consumer, project, token)?;
        let read_window = response_window(facts.size(), head, range, facts.playback())
            .map_err(RangeFailure::runtime_error)?;
        let mime = facts.mime().to_owned();
        let mut bytes = Vec::new();
        if !head {
            let mut file = if read_window.partial {
                source.open_range(
                    consumer,
                    project,
                    token,
                    read_window.offset,
                    read_window.length,
                )?
            } else {
                source.open(consumer, project, token)?
            };
            let cancelled = file.cancelled();
            let result = tokio::select! {
                biased;
                _ = cancelled => Err(RuntimeError::AddressDenied),
                result = file.read_to_end(&mut bytes) => {
                    result.map_err(|_| svode_runtime::content_source::source_changed_error())
                },
            };
            if let Err(error) = result {
                source.validate(consumer, project, token)?;
                return Err(error);
            }
            if bytes.len() as u64 != read_window.length {
                return Err(RuntimeError::RuntimeUnavailable);
            }
        }
        Ok((mime, read_window, bytes))
    }
    .await;
    source.validate(consumer, project, token)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn response_uses_exact_range_headers_and_preserves_ordinary_policy() {
        let total = 100_000_000;
        let window = response_window(total, false, Some("bytes=11-12"), true).unwrap();
        let partial = response(Ok(("audio/wav".into(), window, vec![1, 2])));
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.headers()["Content-Range"], "bytes 11-12/100000000");
        assert_eq!(partial.headers()["Content-Length"], "2");
        assert_eq!(partial.headers()["Accept-Ranges"], "bytes");
        let head = response(Ok((
            "audio/wav".into(),
            response_window(total, true, None, true).unwrap(),
            vec![],
        )));
        assert_eq!(head.headers()["Content-Length"], total.to_string());
        assert!(head.body().is_empty());
        let invalid = response(Err(RangeFailure::Unsatisfiable(total).runtime_error()));
        assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(invalid.headers()["Content-Range"], "bytes */100000000");
        let full = response(Err(
            RangeFailure::FullResponseTooLarge(total).runtime_error()
        ));
        assert_eq!(full.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let ordinary = response(Ok((
            "image/svg+xml".into(),
            response_window(1, false, Some("bytes=0-"), false).unwrap(),
            vec![1],
        )));
        assert_eq!(ordinary.status(), StatusCode::OK);
        assert!(!ordinary.headers().contains_key("Accept-Ranges"));
        assert_eq!(
            ordinary.headers()["Content-Security-Policy"],
            "default-src 'none'; style-src 'unsafe-inline'; sandbox"
        );
    }
}
