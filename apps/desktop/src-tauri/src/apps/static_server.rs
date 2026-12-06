//! The client-only, per-open loopback presentation bridge. All source paths,
//! resource eligibility, metadata and bytes belong to ContentSourceState.
use serde::Serialize;
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use svode_runtime::{
    RuntimeError,
    content_source::{
        ContentSourceState,
        web::{Theme, WebResource, WebResourceDescriptor, WebSourceDescriptor},
    },
};
use tauri::{AppHandle, Manager};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::JoinSet,
    time::timeout,
};

use crate::runtime::remote::{RemoteProject, RemoteRoutes};

pub(crate) const WEB_SOURCE_CHANGED_EVENT: &str = "content:web-changed";
const MAX_REQUEST_HEAD_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 32;
const REQUEST_HEAD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebViewport {
    pub capability_token: String,
    pub viewport_url: String,
    pub size_bytes: Option<u64>,
    pub modified_at: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SourceOwner {
    app: AppHandle,
    window: String,
    consumer: String,
    epoch: u64,
    project: Option<PathBuf>,
    route: Option<Arc<RemoteProject>>,
    host: Option<Arc<svode_runtime::identity::RuntimeHost>>,
    session: Option<crate::runtime::remote::session_content::SessionSourceRoute>,
}

impl SourceOwner {
    pub(crate) fn embedded(
        app: &AppHandle,
        window: &str,
        consumer: &str,
        epoch: u64,
        project: Option<PathBuf>,
        host: Option<Arc<svode_runtime::identity::RuntimeHost>>,
    ) -> Self {
        Self {
            app: app.clone(),
            window: window.into(),
            consumer: consumer.into(),
            epoch,
            project,
            route: None,
            host,
            session: None,
        }
    }
    pub(crate) fn remote(
        app: &AppHandle,
        window: &str,
        consumer: &str,
        epoch: u64,
        route: Arc<RemoteProject>,
    ) -> Self {
        Self {
            app: app.clone(),
            window: window.into(),
            consumer: consumer.into(),
            epoch,
            project: None,
            host: None,
            route: Some(route),
            session: None,
        }
    }
    pub(crate) fn session(
        app: &AppHandle,
        window: &str,
        consumer: &str,
        epoch: u64,
        source: crate::runtime::remote::session_content::SessionSourceRoute,
    ) -> Self {
        Self {
            app: app.clone(),
            window: window.into(),
            consumer: consumer.into(),
            epoch,
            project: source.web_embedded().map(|(project, _)| project.to_owned()),
            route: source.web_remote(),
            host: None,
            session: Some(source),
        }
    }
    fn source_consumer(&self) -> &str {
        self.session
            .as_ref()
            .and_then(|source| source.web_embedded().map(|(_, consumer)| consumer))
            .unwrap_or(&self.consumer)
    }
    fn current(&self) -> bool {
        if let Some(source) = &self.session {
            return source.current(&self.app).is_ok();
        }
        if self.app.state::<ContentSourceState>().epoch(&self.consumer) != self.epoch {
            return false;
        }
        let routes = self.app.state::<RemoteRoutes>();
        if let Some(route) = &self.route {
            return routes.current(&self.window, route);
        }
        if self.project.is_none() {
            return !routes
                .window(&self.window)
                .is_some_and(|route| route.is_external());
        }
        if routes.is_client_only() || routes.window(&self.window).is_some() {
            return false;
        }
        if let Some(project) = &self.project {
            return self.host.as_ref().is_some_and(|host| {
                self.app
                    .state::<crate::app_windows::AppWindowState>()
                    .admits_content_project(host, &self.window, project)
            });
        }
        true
    }
}

enum Endpoint {
    Window(SourceOwner),
    #[cfg(test)]
    Test {
        sources: Arc<ContentSourceState>,
        project: Option<PathBuf>,
        consumer: String,
    },
}
impl Endpoint {
    fn current(&self) -> bool {
        match self {
            Self::Window(owner) => owner.current(),
            #[cfg(test)]
            Self::Test { .. } => true,
        }
    }
    fn consumer(&self) -> &str {
        match self {
            Self::Window(owner) => &owner.consumer,
            #[cfg(test)]
            Self::Test { consumer, .. } => consumer,
        }
    }
    async fn validate(&self, token: &str) -> Result<(), RuntimeError> {
        if !self.current() {
            return Err(RuntimeError::AddressDenied);
        }
        match self {
            Self::Window(owner) => {
                if let Some(route) = &owner.route {
                    route.validate_web_content(token).await?;
                } else {
                    owner.app.state::<ContentSourceState>().validate_web(
                        owner.source_consumer(),
                        owner.project.as_deref(),
                        token,
                    )?;
                }
            }
            #[cfg(test)]
            Self::Test {
                sources,
                project,
                consumer,
            } => sources.validate_web(consumer, project.as_deref(), token)?,
        }
        if !self.current() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
    fn lifetime(
        &self,
        token: &str,
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>, RuntimeError> {
        let mut lifetime = match self {
            Self::Window(owner) => {
                if let Some(route) = &owner.route {
                    return route.web_lifetime(token);
                }
                owner.app.state::<ContentSourceState>().web_lifetime(
                    owner.source_consumer(),
                    owner.project.as_deref(),
                    token,
                )?
            }
            #[cfg(test)]
            Self::Test {
                sources,
                project,
                consumer,
            } => sources.web_lifetime(consumer, project.as_deref(), token)?,
        };
        Ok(Box::pin(async move {
            let _ = lifetime.wait_for(Option::is_some).await;
        }))
    }
    fn revoke(&self, token: &str) {
        match self {
            Self::Window(owner) => {
                if let Some(source) = &owner.session {
                    source.release_web(&owner.app, token);
                    return;
                }
                if let Some(route) = &owner.route {
                    route.release_content_token(token);
                } else {
                    let sources = owner.app.state::<ContentSourceState>();
                    if let Some(project) = &owner.project {
                        sources.revoke(&owner.consumer, project, token);
                    } else {
                        sources.web_revoke_local(&owner.consumer, token);
                    }
                }
            }
            #[cfg(test)]
            Self::Test {
                sources,
                project,
                consumer,
            } => {
                if let Some(project) = project {
                    sources.revoke(consumer, project, token);
                } else {
                    sources.web_revoke_local(consumer, token);
                }
            }
        }
    }

    async fn resource(
        &self,
        token: &str,
        relative: &str,
        theme: Theme,
        head: bool,
        queue: Arc<Semaphore>,
    ) -> Result<(WebResourceDescriptor, Option<Body>), RuntimeError> {
        if !self.current() {
            return Err(RuntimeError::AddressDenied);
        }
        match self {
            Self::Window(owner) => {
                if let Some(route) = &owner.route {
                    let (facts, body) = route.web_resource(token, relative, theme, head).await?;
                    if !self.current() {
                        return Err(RuntimeError::AddressDenied);
                    }
                    return Ok((
                        facts,
                        body.map(|(stream, permit, cancelled)| {
                            Body::Remote(stream, permit, cancelled)
                        }),
                    ));
                }
                let sources = owner.app.state::<ContentSourceState>();
                self.embedded_resource(
                    &sources,
                    owner.source_consumer(),
                    owner.project.as_deref(),
                    token,
                    relative,
                    theme,
                    head,
                    queue,
                )
                .await
            }
            #[cfg(test)]
            Self::Test {
                sources, project, ..
            } => {
                self.embedded_resource(
                    sources,
                    self.consumer(),
                    project.as_deref(),
                    token,
                    relative,
                    theme,
                    head,
                    queue,
                )
                .await
            }
        }
    }
    async fn embedded_resource(
        &self,
        sources: &ContentSourceState,
        consumer: &str,
        project: Option<&Path>,
        token: &str,
        relative: &str,
        theme: Theme,
        head: bool,
        queue: Arc<Semaphore>,
    ) -> Result<(WebResourceDescriptor, Option<Body>), RuntimeError> {
        let permit = queue
            .acquire_owned()
            .await
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        if !self.current() {
            return Err(RuntimeError::AddressDenied);
        }
        let facts = sources
            .prepare_web_resource(consumer, project, token, relative, theme, head)
            .await?;
        let body = if head {
            None
        } else {
            let resource = sources.open_web_resource(
                consumer,
                project,
                token,
                facts.ticket.as_deref().ok_or(RuntimeError::AddressDenied)?,
            )?;
            if resource.length() != facts.length {
                return Err(RuntimeError::AddressDenied);
            }
            Some(Body::Local(Box::new(resource), permit))
        };
        if !self.current() {
            return Err(RuntimeError::AddressDenied);
        }
        Ok((facts, body))
    }
}

enum Body {
    Local(Box<WebResource>, OwnedSemaphorePermit),
    Remote(
        svode_runtime::channel::ByteStream,
        OwnedSemaphorePermit,
        std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    ),
}
impl Body {
    async fn send(&mut self, stream: &mut TcpStream, mut remaining: u64) -> std::io::Result<()> {
        match self {
            Body::Local(reader, _permit) => {
                // revocation and source changes can interrupt a stalled
                // socket even before the next read, not just the listener.
                let cancelled = reader.cancelled();
                tokio::select! {
                    _=cancelled=>Err(std::io::Error::other("source changed")),
                    result=async {
                        let copied=tokio::io::copy(reader,stream).await?;
                        if copied!=remaining {return Err(std::io::Error::other("source shortened"));}
                        Ok(())
                    }=>result,
                }
            }
            Body::Remote(reader, _permit, cancelled) => {
                // Confirm credit only after the local socket accepted the
                // block; failure/revision ends an already-stalled write.
                tokio::select! {
                    _=cancelled.as_mut()=>Err(std::io::Error::other("source changed")),
                    result=async {
                        while let Some((bytes,confirmation))=reader.read_unconfirmed().await.map_err(std::io::Error::other)?{
                            if bytes.len() as u64>remaining{return Err(std::io::Error::other("source length mismatch"));}
                            stream.write_all(&bytes).await?;
                            confirmation.confirm();
                            remaining-=bytes.len() as u64;
                        }
                        if remaining!=0{return Err(std::io::Error::other("source shortened"));}
                        Ok(())
                    }=>result
                }
            }
        }
    }
}

struct ServedSource {
    endpoint: Arc<Endpoint>,
    shutdown: watch::Sender<bool>,
    theme: Arc<Mutex<Theme>>,
}
#[derive(Default)]
pub(crate) struct AppSourceState {
    pub(crate) local_views: crate::runtime::remote::app_view::LocalAppViews,
    servers: Arc<Mutex<HashMap<String, ServedSource>>>,
    reads: Mutex<HashMap<String, Arc<Semaphore>>>,
}
impl AppSourceState {
    pub(crate) fn new() -> Self {
        Self::default()
    }
    pub(crate) async fn issue(
        &self,
        descriptor: WebSourceDescriptor,
        owner: SourceOwner,
        theme: Theme,
    ) -> Result<WebViewport, RuntimeError> {
        self.serve(descriptor, Endpoint::Window(owner), theme).await
    }
    async fn serve(
        &self,
        descriptor: WebSourceDescriptor,
        endpoint: Endpoint,
        theme: Theme,
    ) -> Result<WebViewport, RuntimeError> {
        let token = descriptor.capability_token;
        let endpoint = Arc::new(endpoint);
        if !endpoint.current() {
            endpoint.revoke(&token);
            return Err(RuntimeError::AddressDenied);
        }
        let lifetime = endpoint
            .lifetime(&token)
            .inspect_err(|_| endpoint.revoke(&token))?;
        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
            Ok(listener) => listener,
            Err(_) => {
                endpoint.revoke(&token);
                return Err(RuntimeError::RuntimeUnavailable);
            }
        };
        if !endpoint.current() {
            endpoint.revoke(&token);
            return Err(RuntimeError::AddressDenied);
        }
        let address = listener
            .local_addr()
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        let mut url = tauri::Url::parse(&format!("http://{address}/"))
            .map_err(|_| RuntimeError::RuntimeUnavailable)?;
        url.set_path(&descriptor.entry.replace('%', "%25"));
        let shutdown = watch::channel(false);
        let theme = Arc::new(Mutex::new(theme));
        let queue = self
            .reads
            .lock()
            .unwrap()
            .entry(endpoint.consumer().to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone();
        self.servers.lock().unwrap().insert(
            token.clone(),
            ServedSource {
                endpoint: endpoint.clone(),
                shutdown: shutdown.0,
                theme: theme.clone(),
            },
        );
        let weak = Arc::downgrade(&self.servers);
        let served_token = token.clone();
        tauri::async_runtime::spawn(async move {
            run_server(
                listener,
                endpoint.clone(),
                served_token.clone(),
                theme,
                queue,
                shutdown.1,
                lifetime,
            )
            .await;
            let retained = weak.upgrade().is_some_and(|servers| {
                let mut servers = servers.lock().unwrap();
                if servers
                    .get(&served_token)
                    .is_some_and(|s| Arc::ptr_eq(&s.endpoint, &endpoint))
                {
                    servers.remove(&served_token);
                    true
                } else {
                    false
                }
            });
            endpoint.revoke(&served_token);
            if retained
                && let Endpoint::Window(owner) = endpoint.as_ref()
                && owner.session.is_some()
            {
                use tauri::Emitter;
                let _ = owner.app.emit_to(
                    &owner.consumer,
                    super::WEB_SOURCE_CHANGED_EVENT,
                    serde_json::json!({"capabilityToken":served_token,"invalid":true}),
                );
            }
        });
        Ok(WebViewport {
            capability_token: token,
            viewport_url: url.to_string(),
            size_bytes: descriptor.size_bytes,
            modified_at: descriptor.modified_at,
        })
    }
    /// Source view/export only for this exact isolated session opening.
    pub(crate) async fn inspect_session_raw(
        &self,
        consumer: &str,
        token: &str,
    ) -> Result<serde_json::Value, RuntimeError> {
        let endpoint = self
            .servers
            .lock()
            .unwrap()
            .get(token)
            .filter(|s| s.endpoint.consumer() == consumer && !*s.shutdown.borrow())
            .map(|s| s.endpoint.clone())
            .ok_or(RuntimeError::AddressDenied)?;
        #[cfg(not(test))]
        let Endpoint::Window(owner) = endpoint.as_ref();
        #[cfg(test)]
        let Endpoint::Window(owner) = endpoint.as_ref() else {
            return Err(RuntimeError::AddressDenied);
        };
        let source = owner.session.as_ref().ok_or(RuntimeError::AddressDenied)?;
        let value = source.issue_web_raw(&owner.app, token).await?;
        let raw = value["capabilityToken"]
            .as_str()
            .ok_or(RuntimeError::AddressDenied)?;
        let routes = owner.app.state::<RemoteRoutes>();
        let binding = routes
            .session_content
            .get(consumer, raw)?
            .ok_or(RuntimeError::AddressDenied)?;
        if let Err(error) = binding.validate(&owner.app).await {
            routes
                .session_content
                .release_token(&owner.app, consumer, raw);
            return Err(error);
        }
        if !self
            .servers
            .lock()
            .unwrap()
            .get(token)
            .is_some_and(|s| Arc::ptr_eq(&s.endpoint, &endpoint) && !*s.shutdown.borrow())
            || !endpoint.current()
        {
            if let Some(raw) = value["capabilityToken"].as_str() {
                owner
                    .app
                    .state::<RemoteRoutes>()
                    .session_content
                    .release_token(&owner.app, consumer, raw);
            }
            return Err(RuntimeError::AddressDenied);
        }
        Ok(value)
    }

    pub(crate) async fn validate(&self, consumer: &str, token: &str) -> Result<(), RuntimeError> {
        let endpoint = self
            .servers
            .lock()
            .unwrap()
            .get(token)
            .filter(|s| s.endpoint.consumer() == consumer)
            .map(|s| s.endpoint.clone())
            .ok_or(RuntimeError::AddressDenied)?;
        let result = endpoint.validate(token).await;
        if result.is_err() {
            self.revoke(consumer, token);
            return result;
        }
        if !self
            .servers
            .lock()
            .unwrap()
            .get(token)
            .is_some_and(|s| Arc::ptr_eq(&s.endpoint, &endpoint) && !*s.shutdown.borrow())
            || !endpoint.current()
        {
            return Err(RuntimeError::AddressDenied);
        }
        Ok(())
    }
    pub(crate) fn set_theme(
        &self,
        consumer: &str,
        token: &str,
        theme: Theme,
    ) -> Result<(), RuntimeError> {
        let servers = self.servers.lock().unwrap();
        let served = servers
            .get(token)
            .filter(|source| source.endpoint.consumer() == consumer && source.endpoint.current())
            .ok_or(RuntimeError::AddressDenied)?;
        *served.theme.lock().unwrap() = theme;
        Ok(())
    }
    pub(crate) fn revoke(&self, consumer: &str, token: &str) {
        let served = {
            let mut servers = self.servers.lock().unwrap();
            if servers
                .get(token)
                .is_some_and(|s| s.endpoint.consumer() == consumer)
            {
                servers.remove(token)
            } else {
                None
            }
        };
        if let Some(served) = served {
            served.shutdown.send_replace(true);
            served.endpoint.revoke(token);
        }
    }
    pub(crate) fn release_webview(&self, consumer: &str) {
        self.local_views.release(self, consumer);
        let tokens: Vec<_> = self
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, source)| source.endpoint.consumer() == consumer)
            .map(|(token, _)| token.clone())
            .collect();
        for token in tokens {
            self.revoke(consumer, &token);
        }
    }
}
impl Drop for AppSourceState {
    fn drop(&mut self) {
        for (token, served) in std::mem::take(&mut *self.servers.lock().unwrap()) {
            served.shutdown.send_replace(true);
            served.endpoint.revoke(&token);
        }
    }
}

async fn run_server(
    listener: TcpListener,
    endpoint: Arc<Endpoint>,
    token: String,
    theme: Arc<Mutex<Theme>>,
    queue: Arc<Semaphore>,
    mut shutdown: watch::Receiver<bool>,
    lifetime: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
) {
    let Ok(authority) = listener.local_addr().map(|a| Arc::new(a.to_string())) else {
        return;
    };
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut tasks = JoinSet::new();
    tokio::pin!(lifetime);
    loop {
        tokio::select! {
            biased;
            _=shutdown.wait_for(|v|*v)=>break,
            _=&mut lifetime=>break,
            _=tasks.join_next(),if !tasks.is_empty()=>{},
            accepted=listener.accept()=>{
                let Ok((stream,_))=accepted else{break};
                let Ok(permit)=connections.clone().try_acquire_owned()else{drop(stream);continue};
                let endpoint=endpoint.clone();let token=token.clone();let theme=theme.clone();let queue=queue.clone();let authority=authority.clone();
                tasks.spawn(async move{let _permit=permit;let _=serve_connection(stream,&authority,&endpoint,&token,theme,queue).await;});
            }
        }
    }
    // Explicitly cancel accepted sockets including read-head wait, queued
    // resource requests and blocked byte writes. Stop travels with dropped
    // R2 readers; the source is revoked by the owning bridge.
    drop(listener);
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

async fn serve_connection(
    mut stream: TcpStream,
    authority: &str,
    endpoint: &Endpoint,
    token: &str,
    theme: Arc<Mutex<Theme>>,
    queue: Arc<Semaphore>,
) -> std::io::Result<()> {
    let request = match timeout(REQUEST_HEAD_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(r)) => r,
        Ok(Err(f)) => return write_failure(&mut stream, f).await,
        Err(_) => return write_failure(&mut stream, HttpFailure::RequestTimeout).await,
    };
    match request.host.as_deref() {
        Some(host) if host == authority => {}
        Some(_) => return write_failure(&mut stream, HttpFailure::MisdirectedRequest).await,
        None => return write_failure(&mut stream, HttpFailure::BadRequest).await,
    }
    let relative = match request_path(&request.target) {
        Ok(path) => path,
        Err(f) => return write_failure(&mut stream, f).await,
    };
    let theme = *theme.lock().unwrap();
    let result = endpoint
        .resource(
            token,
            &relative,
            theme,
            request.method == RequestMethod::Head,
            queue,
        )
        .await;
    let (facts, mut body) = match result {
        Ok(result) => result,
        Err(error) => {
            let failure = if matches!(error,RuntimeError::Operation{ref evidence,..} if evidence["kind"]=="path_unresolved")
            {
                HttpFailure::BadRequest
            } else {
                HttpFailure::NotFound
            };
            return write_failure(&mut stream, failure).await;
        }
    };
    if !endpoint.current() || !svode_runtime::content_source::web::allowed_web_mime(&facts.mime) {
        return stream.shutdown().await;
    }
    stream
        .write_all(success_header(facts.length, &facts.mime).as_bytes())
        .await?;
    if let Some(body) = body.as_mut() {
        body.send(&mut stream, facts.length).await?;
    }
    stream.shutdown().await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestMethod {
    Get,
    Head,
}

struct StaticRequest {
    method: RequestMethod,
    target: String,
    host: Option<String>,
}

async fn read_request(stream: &mut TcpStream) -> Result<StaticRequest, HttpFailure> {
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| HttpFailure::BadRequest)?;
        if read == 0 {
            return Err(HttpFailure::BadRequest);
        }
        request.extend_from_slice(&chunk[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if request.len() > MAX_REQUEST_HEAD_BYTES {
            return Err(HttpFailure::HeaderTooLarge);
        }
    }
    if request.len() > MAX_REQUEST_HEAD_BYTES {
        return Err(HttpFailure::HeaderTooLarge);
    }

    let head = std::str::from_utf8(&request).map_err(|_| HttpFailure::BadRequest)?;
    let mut lines = head.lines();
    let mut parts = lines
        .next()
        .ok_or(HttpFailure::BadRequest)?
        .split_ascii_whitespace();
    let method = match parts.next() {
        Some("GET") => RequestMethod::Get,
        Some("HEAD") => RequestMethod::Head,
        Some(_) => return Err(HttpFailure::MethodNotAllowed),
        None => return Err(HttpFailure::BadRequest),
    };
    let target = parts.next().ok_or(HttpFailure::BadRequest)?;
    let version = parts.next().ok_or(HttpFailure::BadRequest)?;
    if parts.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(HttpFailure::BadRequest);
    }
    let mut host = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpFailure::BadRequest);
        };
        if name.eq_ignore_ascii_case("host")
            && host
                .replace(value.trim_matches([' ', '\t']).to_string())
                .is_some()
        {
            return Err(HttpFailure::BadRequest);
        }
    }
    Ok(StaticRequest {
        method,
        target: target.to_string(),
        host,
    })
}

/// The decoded path of a request target without its leading slash.
fn request_path(target: &str) -> Result<String, HttpFailure> {
    let encoded_path = target
        .split_once('?')
        .map_or(target, |(path, _)| path)
        .strip_prefix('/')
        .ok_or(HttpFailure::BadRequest)?;
    percent_decode(encoded_path).ok_or(HttpFailure::BadRequest)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpFailure {
    BadRequest,
    NotFound,
    MethodNotAllowed,
    MisdirectedRequest,
    HeaderTooLarge,
    RequestTimeout,
}

async fn write_failure(stream: &mut TcpStream, failure: HttpFailure) -> std::io::Result<()> {
    let (status, message) = match failure {
        HttpFailure::BadRequest => ("400 Bad Request", "Bad Request"),
        HttpFailure::NotFound => ("404 Not Found", "Not Found"),
        HttpFailure::MethodNotAllowed => ("405 Method Not Allowed", "Method Not Allowed"),
        HttpFailure::MisdirectedRequest => ("421 Misdirected Request", "Misdirected Request"),
        HttpFailure::HeaderTooLarge => (
            "431 Request Header Fields Too Large",
            "Request Header Fields Too Large",
        ),
        HttpFailure::RequestTimeout => ("408 Request Timeout", "Request Timeout"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn success_header(content_length: u64, mime_type: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime_type}\r\nContent-Length: {content_length}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self' data: blob: http: https:; script-src 'self' 'unsafe-inline' 'unsafe-eval' http: https:; style-src 'self' 'unsafe-inline' http: https:; connect-src 'self' http: https: ws: wss:; img-src 'self' data: blob: http: https:; font-src 'self' data: http: https:; media-src 'self' blob: http: https:; worker-src 'self' blob:; frame-src http: https:; object-src 'none'; base-uri 'self'\r\nConnection: close\r\n\r\n"
    )
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let high = *bytes.get(index + 1)?;
        let low = *bytes.get(index + 2)?;
        decoded.push((hex(high)? << 4) | hex(low)?);
        index += 3;
    }
    String::from_utf8(decoded).ok()
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use svode_runtime::content_source::web::WebSourceKind;
    fn project(root: &Path) {
        svode_core::space_config::write(
            root,
            &svode_core::space_config::SpaceConfig {
                name: "Loopback fixture".into(),
                description: String::new(),
                icon: "folder".into(),
                spaces: None,
                agent: None,
                defaults: None,
                git: None,
                assets: None,
                tree: None,
                extensions: Default::default(),
            },
        )
        .unwrap();
    }
    async fn request(url: &str, target: &str, method: &str, host: Option<&str>) -> String {
        let url = tauri::Url::parse(url).unwrap();
        let port = url.port().unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let raw = match host {
            Some(host) => format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            None => format!("{method} {target} HTTP/1.1\r\n\r\n"),
        };
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut result = String::new();
        stream.read_to_string(&mut result).await.unwrap();
        result
    }
    fn authority(url: &str) -> String {
        let url = tauri::Url::parse(url).unwrap();
        format!("127.0.0.1:{}", url.port().unwrap())
    }
    fn status(value: &str) -> &str {
        value.lines().next().unwrap_or_default()
    }
    fn body(value: &str) -> &str {
        value.split_once("\r\n\r\n").map_or("", |(_, body)| body)
    }
    async fn port_closes(url: &str) {
        let port = tauri::Url::parse(url).unwrap().port().unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    async fn issue(
        state: &AppSourceState,
        sources: Arc<ContentSourceState>,
        consumer: &str,
        root: &Path,
        path: &str,
        kind: WebSourceKind,
        theme: Theme,
    ) -> WebViewport {
        let descriptor = sources
            .issue_test_web(consumer, root, None, path, kind, Arc::new(|_, _| {}))
            .unwrap();
        state
            .serve(
                descriptor,
                Endpoint::Test {
                    sources,
                    project: Some(root.to_owned()),
                    consumer: consumer.into(),
                },
                theme,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn exact_host_and_static_sources_support_nested_resources_head_and_revoke() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let app = root.join("dash");
        let public = app.join("public");
        fs::create_dir_all(public.join("nested")).unwrap();
        fs::write(
            app.join("app.yaml"),
            "runtime:\n  type: static\n  publicRoot: public\n  entry: nested/index.html\n",
        )
        .unwrap();
        fs::write(public.join("nested/index.html"), "static raw").unwrap();
        fs::write(public.join("app.js"), "export {};").unwrap();
        fs::write(app.join("secret.txt"), "secret").unwrap();
        let sources = Arc::new(ContentSourceState::default());
        let state = AppSourceState::new();
        let view = issue(
            &state,
            sources.clone(),
            "main",
            &root,
            "dash",
            WebSourceKind::StaticApp,
            Theme::Dark,
        )
        .await;
        let url = &view.viewport_url;
        let own = authority(url);
        assert!(url.ends_with("/nested/index.html"));
        assert_eq!(
            body(&request(url, "/", "GET", Some(&own)).await),
            "static raw"
        );
        let js = request(url, "/app.js?v=2", "GET", Some(&own)).await;
        assert_eq!(status(&js), "HTTP/1.1 200 OK");
        assert!(js.contains("text/javascript; charset=utf-8"));
        assert_eq!(body(&js), "export {};");
        let head = request(url, "/app.js", "HEAD", Some(&own)).await;
        assert!(head.contains("Content-Length: 10"));
        assert!(body(&head).is_empty());
        for bad in ["localhost", "example.com", "127.0.0.1:1"] {
            assert_eq!(
                status(&request(url, "/", "GET", Some(bad)).await),
                "HTTP/1.1 421 Misdirected Request"
            );
        }
        assert_eq!(
            status(&request(url, "/", "GET", None).await),
            "HTTP/1.1 400 Bad Request"
        );
        assert_eq!(
            status(&request(url, "/%2e%2e/secret.txt", "GET", Some(&own)).await),
            "HTTP/1.1 400 Bad Request"
        );
        assert_eq!(
            status(&request(url, "/", "POST", Some(&own)).await),
            "HTTP/1.1 405 Method Not Allowed"
        );
        let other = issue(
            &state,
            sources,
            "other",
            &root,
            "dash",
            WebSourceKind::StaticApp,
            Theme::Light,
        )
        .await;
        assert_ne!(authority(url), authority(&other.viewport_url));
        let port = tauri::Url::parse(url).unwrap().port().unwrap();
        let mut accepted = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        accepted.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        state.revoke("other", &view.capability_token);
        assert_eq!(
            body(&request(url, "/", "GET", Some(&own)).await),
            "static raw"
        );
        state.release_webview("main");
        port_closes(url).await;
        let mut bytes = [0u8; 1];
        assert!(
            timeout(Duration::from_secs(2), accepted.read(&mut bytes))
                .await
                .unwrap()
                .map_or(true, |n| n == 0)
        );
        assert_eq!(
            body(
                &request(
                    &other.viewport_url,
                    "/",
                    "GET",
                    Some(&authority(&other.viewport_url))
                )
                .await
            ),
            "static raw"
        );
        state.release_webview("other");
    }

    #[tokio::test]
    async fn document_profiles_keep_hidden_and_wide_root_policy_theme_and_origins() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let report = root.join(".reports");
        fs::create_dir_all(report.join("data")).unwrap();
        fs::create_dir_all(report.join(".git")).unwrap();
        fs::write(report.join("report %.html"), "<p>fragment").unwrap();
        fs::write(report.join("data/data.csv"), "csv").unwrap();
        fs::write(report.join(".git/config"), "private").unwrap();
        fs::write(report.join(".env"), "secret").unwrap();
        fs::write(root.join("root.htm"), "<p>root").unwrap();
        fs::write(root.join("sibling.txt"), "sibling").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("sibling.txt"), report.join("link.txt")).unwrap();
        let sources = Arc::new(ContentSourceState::default());
        let state = AppSourceState::new();
        let view = issue(
            &state,
            sources.clone(),
            "main",
            &root,
            ".reports/report %.html",
            WebSourceKind::Html,
            Theme::Light,
        )
        .await;
        let url = &view.viewport_url;
        let host = authority(url);
        let entry = request(url, "/", "GET", Some(&host)).await;
        assert!(entry.contains("data-theme=\"light\""));
        assert!(entry.contains("Referrer-Policy: no-referrer"));
        let linked = request(url, "/data/data.csv?x=2", "GET", Some(&host)).await;
        assert_eq!(body(&linked), "csv");
        for hidden in ["/.git/config", "/.env", "/link.txt"] {
            let res = request(url, hidden, "GET", Some(&host)).await;
            assert!(
                !res.contains("secret") && !res.contains("private") && !res.contains("sibling")
            );
            assert_ne!(status(&res), "HTTP/1.1 200 OK");
        }
        state
            .set_theme("main", &view.capability_token, Theme::Dark)
            .unwrap();
        assert!(
            request(url, "/", "GET", Some(&host))
                .await
                .contains("data-theme=\"dark\"")
        );
        let wide = issue(
            &state,
            sources,
            "main",
            &root,
            "root.htm",
            WebSourceKind::Html,
            Theme::Light,
        )
        .await;
        let widehost = authority(&wide.viewport_url);
        assert!(
            request(&wide.viewport_url, "/", "GET", Some(&widehost))
                .await
                .contains("<p>root")
        );
        assert_ne!(
            status(&request(&wide.viewport_url, "/sibling.txt", "GET", Some(&widehost)).await),
            "HTTP/1.1 200 OK"
        );
        assert_ne!(authority(url), widehost);
        state.release_webview("main");
        port_closes(url).await;
        port_closes(&wide.viewport_url).await;
    }

    #[tokio::test]
    async fn stalled_socket_is_cancelled_by_allowed_resource_change_and_root_still_reloads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        project(&root);
        let app = root.join("dash");
        let public = app.join("public");
        fs::create_dir_all(&public).unwrap();
        fs::write(
            app.join("app.yaml"),
            "runtime:\n  type: static\n  publicRoot: public\n  entry: index.html\n",
        )
        .unwrap();
        fs::write(public.join("index.html"), "entry").unwrap();
        fs::write(public.join("style.css"), "first").unwrap();
        let size = 32 * 1024 * 1024;
        fs::File::create(public.join("large.bin"))
            .unwrap()
            .set_len(size)
            .unwrap();
        let sources = Arc::new(ContentSourceState::default());
        let state = AppSourceState::new();
        let view = issue(
            &state,
            sources.clone(),
            "main",
            &root,
            "dash",
            WebSourceKind::StaticApp,
            Theme::Light,
        )
        .await;
        let url = &view.viewport_url;
        let host = authority(url);
        let port = tauri::Url::parse(url).unwrap().port().unwrap();
        let mut stalled = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        stalled
            .write_all(format!("GET /large.bin HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut head = vec![0; 1024];
        let read = timeout(Duration::from_secs(3), stalled.read(&mut head))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&head[..read]).contains("200 OK"));
        // Stop reading. A second host resource cannot enter while the
        // first reader holds the bounded transfer permit.
        let probe = sources
            .prepare_web_resource(
                "main",
                Some(&root),
                &view.capability_token,
                "style.css",
                Theme::Light,
                false,
            )
            .await
            .unwrap();
        assert!(matches!(
            sources.open_web_resource(
                "main",
                Some(&root),
                &view.capability_token,
                probe.ticket.as_deref().unwrap()
            ),
            Err(RuntimeError::TransportBusy)
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        fs::write(public.join("style.css"), "second").unwrap();
        let mut changes = svode_runtime::watcher::ByteSourceChanges::default();
        sources.collect_web_changes(
            svode_runtime::watcher::ByteSourceObservation {
                root: &root,
                path: &public.join("style.css"),
                removed_directory: false,
                received_at: std::time::Instant::now(),
            },
            &mut changes,
        );
        sources.publish_web_changes(changes);
        let mut remainder = vec![];
        timeout(Duration::from_secs(3), stalled.read_to_end(&mut remainder))
            .await
            .unwrap()
            .ok();
        assert!(
            ((remainder.len() + read) as u64) < size,
            "old response did not finish"
        );
        assert_eq!(
            body(&request(url, "/style.css", "GET", Some(&host)).await),
            "second"
        );
        state.release_webview("main");
    }

    #[test]
    fn percent_decoder_rejects_malformed_and_non_utf8_paths() {
        for bad in ["%", "%2", "%zz", "%ff"] {
            assert!(percent_decode(bad).is_none());
        }
        assert_eq!(
            percent_decode("hello%20world%25").as_deref(),
            Some("hello world%")
        );
    }
}
