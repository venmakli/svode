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
    let routes = app.state::<crate::runtime::remote::RemoteRoutes>();
    if let Some(route) = routes.window(window.label()) {
        let result = route.read_content(token, head).await?;
        if !routes.current(window.label(), &route) {
            return Err(RuntimeError::RuntimeRestarted);
        }
        return Ok(result);
    }
    let source = app.state::<ContentSourceState>();
    let context = app.state::<svode_runtime::agent_context::state::AgentContextState>();
    let mut file = source.open_for_consumer(&context, label, token)?;
    let length = file.length();
    let mime = file.mime().to_owned();
    let mut bytes = Vec::new();
    if !head {
        file.read_to_end(&mut bytes)
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        if bytes.len() as u64 != length {
            return Err(RuntimeError::RuntimeUnavailable);
        }
    }
    Ok((mime, length, bytes))
}
