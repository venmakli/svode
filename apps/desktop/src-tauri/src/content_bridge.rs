//! Client-only address bridge. Every source stays on its issued byte
//! channel.
use svode_protocol::RuntimeError;
use svode_protocol::range::ReadWindow;
use svode_runtime::content_source::ContentSourceState;
use tauri::{
    AppHandle, Manager, UriSchemeResponder,
    http::{Method, Request, Response, StatusCode},
};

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
    Err(RuntimeError::AddressDenied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use svode_protocol::range::{RangeFailure, response_window};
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
