//! Client-only address bridge. The remote source stays on its issued byte
//! channel. Embedded sources use exactly the same source owner and checks.
use svode_runtime::{RuntimeError, content_source::ContentSourceState};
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
        let response = match result {
            Ok((mime, length, bytes)) => Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", mime)
                .header("Content-Length", length)
                .header("Cache-Control", "no-store")
                .header("Access-Control-Allow-Origin", "*")
                .header("X-Content-Type-Options", "nosniff")
                .header(
                    "Content-Security-Policy",
                    "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                )
                .body(bytes)
                .unwrap(),
            Err(error) => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("Access-Control-Allow-Origin", "*")
                .header("Cache-Control", "no-store")
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(&error).unwrap_or_default())
                .unwrap(),
        };
        responder.respond(response);
    });
}
async fn read(
    app: &AppHandle,
    label: &str,
    request: &Request<Vec<u8>>,
) -> Result<(String, u64, Vec<u8>), RuntimeError> {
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
    let sources = app.state::<ContentSourceState>();
    let epoch = sources.epoch(label);
    let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
    if let Some(route) = routes.window(window.label()) {
        let result = route.read_content(token, head).await?;
        if !routes.current(window.label(), &route) || sources.epoch(label) != epoch {
            return Err(RuntimeError::RuntimeRestarted);
        }
        return Ok(result);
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
    let mut file = source.open(label, &project, token)?;
    let length = file.length();
    let mime = file.mime().to_owned();
    let mut bytes = Vec::new();
    if !head {
        if file.read_to_end(&mut bytes).await.is_err() {
            source.validate(label, &project, token)?;
            return Err(svode_runtime::content_source::source_changed_error());
        }
        if bytes.len() as u64 != length {
            return Err(RuntimeError::RuntimeUnavailable);
        }
    }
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
    Ok((mime, length, bytes))
}
