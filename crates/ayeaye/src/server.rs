//! The HTTP shell.
//!
//! One handler for every request, in the daemon's own order: the Host gate,
//! then the route, then the token gate, then the answer. axum is here for what
//! comes next — `/api/stream` is server-sent events, and the app is not usable
//! without them — but nothing in this file decides anything. Every verdict
//! comes from `ayeaye_core::http`, which a test can reach without a socket.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;

use ayeaye_core::dictation;
use ayeaye_core::http::origin::{Origin, Site};
use ayeaye_core::http::route::{Asset, Gate, Route};
use ayeaye_core::http::{auth, login, origin, route};
use ayeaye_core::json;
use ayeaye_core::pane;
use ayeaye_core::peer::{PaneId, Transport};
use ayeaye_core::prompt;
use ayeaye_core::risk::{self, Verdict};
use ayeaye_core::tmux::Pane;
use ayeaye_core::vocab;

/// The header a browser labels a request's provenance with. `http` has no
/// constant for it: it is a fetch-metadata header, newer than the crate's
/// table.
const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// The most body a write endpoint will read.
///
/// `bin/ayeaye`'s `MAX_BODY`, and the same one megabyte. These bodies carry a
/// pane id and a line of dictated text; the limit is what stops a client that
/// announced a gigabyte from being given a gigabyte of this process's memory.
///
/// The limit is the daemon's; the answer to exceeding it is not. The daemon
/// sends 413; this sends the same 400 a truncated body gets, because what
/// `to_bytes` reports is "the body did not arrive" and telling the two apart
/// means reaching into another crate's error to ask which. Nothing legitimate
/// is near the limit — the largest real body is a dictated sentence — so the
/// distinction buys a caller nothing it did not already know.
pub const MAX_BODY: usize = 1 << 20;

/// The most body the dictation endpoint will read.
///
/// `bin/ayeaye`'s `MAX_AUDIO_BODY`, and the same thirty-two megabytes: a couple
/// of minutes of recorded audio is real data, where every other body here is a
/// pane id and a line of text. It is a separate limit rather than a raised
/// [`MAX_BODY`] because raising the one would let every other endpoint be handed
/// thirty-two megabytes of JSON to parse.
pub const MAX_AUDIO_BODY: usize = 32 << 20;

use crate::assets;
use crate::board;
use crate::config::Settings;
use crate::projects;
use crate::session;

/// Build the router.
///
/// Every path and method lands on the one handler, because the gates apply to
/// all of them equally: a per-route layer would have to be remembered again
/// for every endpoint the rest of this milestone adds, and the one that was
/// forgotten would be the hole.
pub fn router(settings: Arc<Settings>) -> Router {
    router_with_hub(settings, Arc::new(crate::hub::Hub::new()))
}

fn router_with_hub(settings: Arc<Settings>, hub: Arc<crate::hub::Hub>) -> Router {
    Router::new()
        .fallback(handle)
        .with_state(App::running(settings, hub))
}

/// Everything the handler needs: what the server was told to be, and the
/// things it is running.
///
/// The picker is built here rather than handed in, so `router`'s signature is
/// unchanged and every server — every test — gets a registry of its own: two
/// tests searching at once must not supersede each other.
#[derive(Clone)]
pub struct App {
    settings: Arc<Settings>,
    hub: Arc<crate::hub::Hub>,
    projects: Arc<projects::Picker>,
    push: Option<Arc<Mutex<crate::push::Store>>>,
}

impl App {
    fn over(settings: Arc<Settings>) -> App {
        let push = settings.push.clone();
        App {
            settings,
            hub: Arc::new(crate::hub::Hub::new()),
            projects: Arc::new(projects::Picker::new(projects::Settings::from_env())),
            push,
        }
    }

    fn running(settings: Arc<Settings>, hub: Arc<crate::hub::Hub>) -> App {
        let mut app = App::over(Arc::clone(&settings));
        app.hub = hub;
        app.hub.start(settings);
        app
    }
}

/// So the handler can still ask for the settings on their own.
impl FromRef<App> for Arc<Settings> {
    fn from_ref(app: &App) -> Arc<Settings> {
        Arc::clone(&app.settings)
    }
}

/// Bind the address the settings resolved to.
///
/// Separate from [`serve`] so a test can ask for the port it actually got —
/// and so the binding a test exercises is this function rather than a line of
/// the test's own, which would prove only that the harness can bind.
pub async fn listen(settings: &Settings) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(settings.address()).await
}

/// Serve on an already-bound listener until the process ends.
///
/// The listener is an argument rather than something built from [`Settings`]
/// here, so a test can bind port 0 and still know which port it got.
pub async fn serve(
    listener: tokio::net::TcpListener,
    settings: Arc<Settings>,
) -> std::io::Result<()> {
    serve_with_hub(listener, settings, Arc::new(crate::hub::Hub::new())).await
}

pub async fn serve_with_hub(
    listener: tokio::net::TcpListener,
    settings: Arc<Settings>,
    hub: Arc<crate::hub::Hub>,
) -> std::io::Result<()> {
    // Started here rather than in `main`, so a server driven by an integration
    // test has the sweeper a real one has. A lease that only expired in
    // production would be a lease nothing ever proved expires.
    crate::fit::sweeper(Arc::clone(&settings));
    // No model sweeper any more. Letting go of an idle model is llama-swap's
    // decision now, and it is better placed to make it: it can see every model
    // on the machine, including the ones ayeaye is not asking for.
    axum::serve(listener, router_with_hub(settings, hub)).await
}

async fn handle(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    // Last, because it consumes the request. Taken here rather than in a route
    // of its own so that every gate below still runs before anything reads it.
    // The body, **unread**. `Bytes` here would have axum buffer it before
    // this function is entered, which would put the reading of an attacker's
    // body above the Host and CSRF gates rather than below them. Taking the
    // stream and draining it at the one place that wants it keeps the order
    // the daemon refuses in, and keeps a refused write costing nothing.
    body: Body,
) -> Response {
    let settings = Arc::clone(&app.settings);
    // The Host gate comes first and applies to everything, pages included:
    // it is what stops a page on an attacker's origin, resolving their name to
    // this address, from talking to this server at all.
    let host = header_str(&headers, header::HOST.as_str()).unwrap_or("");
    if !settings.allowed_hosts.allows(host) {
        return json(StatusCode::FORBIDDEN, r#"{"error":"forbidden"}"#);
    }

    // Then the CSRF gate, and before the token: the daemon's `do_POST` refuses
    // a bad Host and a bad Origin together, in one `_forbidden`, so a write
    // from another site is refused whatever token it carries and cannot be
    // told from a refused Host by its answer.
    if origin::gate(
        method.as_str(),
        header_str(&headers, SEC_FETCH_SITE),
        presented_origin(&headers),
        &settings.allowed_hosts,
    ) == Site::Cross
    {
        return json(StatusCode::FORBIDDEN, r#"{"error":"forbidden"}"#);
    }

    let query = Query::of(uri.query());
    let route = route::resolve(uri.path(), query.token.is_some());

    if route::gate(method.as_str(), route) == Gate::Token {
        let presented = auth::presented_token(
            header_str(&headers, auth::TOKEN_HEADER),
            header_str(&headers, header::COOKIE.as_str()),
        );
        if !auth::authorized(presented, &settings.token) {
            return json(StatusCode::UNAUTHORIZED, r#"{"error":"unauthorized"}"#);
        }
    }

    // Route pane operations only after the public gates have accepted them.
    // The spoke receives the request exactly as the browser sent it, including
    // the qualified id: it owns that id and is the only layer allowed to
    // validate membership or turn it into a tmux target.
    let mut body = body;
    if route == Route::Api && method == Method::GET && uri.path() == "/api/projects" {
        if let Some(host) = query.host.as_deref() {
            let Some(peer) = settings.peers.get(host) else {
                return json(StatusCode::BAD_REQUEST, r#"{"error":"unknown host"}"#);
            };
            if let Some(Transport::Http(base)) = peer.transport() {
                return forward(&settings, base, &method, &uri, &[]).await;
            }
        }
    }
    let query_pane = match (route, &method) {
        (Route::Pane, &Method::GET | &Method::HEAD) => query.id.as_deref(),
        (Route::Prompt, &Method::GET | &Method::HEAD) | (Route::Stream, &Method::GET) => {
            query.pane.as_deref()
        }
        (Route::Api, &Method::GET) if matches!(uri.path(), "/api/session" | "/api/message") => {
            query.pane.as_deref()
        }
        (Route::FilesPreview, &Method::GET | &Method::HEAD) => query.pane.as_deref(),
        _ => None,
    };
    if let Some(qualified) = query_pane
        && let Some(base) = remote(&settings, qualified)
    {
        if route == Route::Stream {
            return forward_stream(&settings, base, &method, &uri).await;
        }
        return forward(&settings, base, &method, &uri, &[]).await;
    }
    if matches!(
        route,
        Route::Resize
            | Route::Answer
            | Route::Send
            | Route::Spawn
            | Route::Kill
            | Route::FilesResolve
    ) && method == Method::POST
    {
        let limit = if route == Route::Resize {
            MAX_RESIZE_BODY
        } else {
            MAX_BODY
        };
        let bytes = match axum::body::to_bytes(body, limit).await {
            Ok(bytes) => bytes,
            Err(_) if route == Route::Resize => {
                return refused(StatusCode::BAD_REQUEST, "bad json");
            }
            Err(_) => return refused(StatusCode::BAD_REQUEST, "bad body"),
        };
        let parsed = json::parse(core::str::from_utf8(&bytes).unwrap_or(""));
        if route == Route::FilesResolve && parsed.is_err() {
            return refused(StatusCode::BAD_REQUEST, "bad json");
        }
        let qualified = parsed.ok().and_then(|value| {
            value
                .get(if route == Route::Spawn {
                    "host"
                } else {
                    "pane"
                })
                .and_then(json::Value::text)
                .map(str::to_owned)
        });
        let destination = qualified.as_deref().and_then(|name| {
            if route == Route::Spawn {
                remote_host(&settings, name)
            } else {
                remote(&settings, name)
            }
        });
        if let Some(base) = destination {
            return forward(&settings, base, &method, &uri, &bytes).await;
        }
        body = Body::from(bytes);
    }

    match route {
        // The handshake is a GET. The daemon has no `do_POST` route for
        // /login, so a POST there falls through to 404 — answering one with a
        // Set-Cookie would be a divergence nobody asked for.
        Route::Login if method == Method::GET => log_in(&settings, &query),
        Route::Asset(asset) if method == Method::GET || method == Method::HEAD => {
            serve_asset(asset)
        }
        Route::Panes if method == Method::GET || method == Method::HEAD => {
            panes(&settings, &app.hub).await
        }
        Route::Pane if method == Method::GET || method == Method::HEAD => {
            terminal(&settings, &query).await
        }
        Route::Resize if method == Method::POST => resize(&settings, body).await,
        // Authenticated by the gate above, whatever it turns out to name. The
        // endpoints live in one module rather than on the router, so they
        // inherit every gate in this handler instead of each having to
        // remember them.
        // Which endpoint answers is decided here rather than in the core's
        // route table: the table's job is the *gate*, and by this line the
        // request has already passed it. What is left is which effect to have,
        // and effects are this crate's.
        //
        // The picker is named before the chain rather than joining it: it is
        // the one `/api/` answer that needs state the chain has no reference
        // to, and threading `App` through `api()` to spare one arm would put
        // the picker's cache in front of every endpoint that does not want it.
        Route::Api if method == Method::GET => match uri.path() {
            "/api/push/public-key" => push_public_key(&app),
            "/api/projects" => {
                let body = app
                    .projects
                    .body(query.q.as_deref().unwrap_or(""), projects::DEFAULT_LIMIT)
                    .await;
                json_owned(StatusCode::OK, body)
            }
            _ => match api(&settings, &uri).await {
                Some((status, body)) => json_owned(status, body),
                None => json(StatusCode::NOT_FOUND, r#"{"error":"not found"}"#),
            },
        },
        Route::Prompt if method == Method::GET || method == Method::HEAD => {
            asked(&settings, query.pane.as_deref().unwrap_or("")).await
        }
        Route::Answer if method == Method::POST => answer(&settings, body).await,
        Route::Dictate if method == Method::POST => dictate(&settings, &query, body).await,
        Route::Voice if method == Method::GET || method == Method::HEAD => {
            json_body(settings.voice.probe().await.body())
        }
        Route::Overview if method == Method::GET || method == Method::HEAD => json_owned(
            StatusCode::OK,
            crate::overview::body(&settings, &app.hub).await,
        ),
        // Like the transcript stream, this is GET only: a HEAD on a body that
        // never ends would promise a lengthless response that cannot finish.
        Route::Events if method == Method::GET => events(settings, Arc::clone(&app.hub)),
        Route::Api if method == Method::POST && uri.path() == "/api/butler" => {
            answered(crate::butler::start(&settings).await)
        }
        Route::Api if method == Method::POST && uri.path() == "/api/butler/reset" => {
            answered(crate::butler::reset(&settings).await)
        }
        Route::Send if method == Method::POST => send(&settings, body).await,
        Route::Api if method == Method::POST => push_write(&app, uri.path(), body).await,
        // GET only, no HEAD: every other read answers HEAD from its GET
        // handler, but this body never ends, so a HEAD would hold the
        // connection open promising bytes that are defined never to come.
        // The daemon refuses HEAD outright, so 404 diverges from nothing.
        Route::Stream if method == Method::GET => stream(&settings, &query).await,
        // A write, and a POST — which is not incidental. The CSRF gate above
        // exempts GET and HEAD, so it is safe only while every write is a POST;
        // mounting this on a GET would put it outside that gate with no test
        // able to notice.
        //
        // The bytes are taken here rather than as a `Bytes` extractor so the
        // body is still unread until below the gates.
        Route::Spawn if method == Method::POST => match body_bytes(body).await {
            Ok(bytes) => answered(crate::agent::spawn(&settings, &bytes).await),
            Err(response) => response,
        },
        Route::Kill if method == Method::POST => match body_bytes(body).await {
            Ok(bytes) => answered(crate::agent::kill(&settings, &bytes).await),
            Err(response) => response,
        },
        // A POST, like every write — though this one writes nothing: the
        // reference is free text out of a transcript, and free text belongs
        // in a body. Gated by the POST rule either way.
        Route::FilesResolve if method == Method::POST => match read_body(body).await {
            Ok(asked) => {
                let (status, body) = crate::files::resolve(&settings, &asked).await;
                body_of(status, body)
            }
            Err(refusal) => refusal,
        },
        Route::FilesPreview if method == Method::GET || method == Method::HEAD => {
            preview(
                &settings,
                query.pane.as_deref().unwrap_or(""),
                query.path.as_deref().unwrap_or(""),
                query.line.as_deref().unwrap_or(""),
            )
            .await
        }
        // An `/api/` path that got this far is authenticated and simply does
        // not exist yet; an unknown path never needed a token to be told so;
        // and a method with no route here is the same answer the daemon gives.
        Route::Panes
        | Route::Pane
        | Route::Resize
        | Route::Prompt
        | Route::Answer
        | Route::Send
        | Route::Spawn
        | Route::Kill
        | Route::Dictate
        | Route::Voice
        | Route::Overview
        | Route::FilesResolve
        | Route::FilesPreview
        | Route::Stream
        | Route::Events
        | Route::Api
        | Route::NotFound
        | Route::Login
        | Route::Asset(_) => json(StatusCode::NOT_FOUND, r#"{"error":"not found"}"#),
    }
}

/// The HTTP transport for a qualified id, if it names another machine.
fn remote<'a>(settings: &'a Settings, qualified: &str) -> Option<&'a str> {
    let (peer, _) = settings.peers.route(qualified).ok()?;
    match peer.transport() {
        None => None,
        Some(Transport::Http(url)) => Some(url),
    }
}

fn remote_host<'a>(settings: &'a Settings, host: &str) -> Option<&'a str> {
    match settings.peers.get(host)?.transport() {
        Some(Transport::Http(url)) => Some(url),
        None => None,
    }
}

async fn forward(
    settings: &Settings,
    base: &str,
    method: &Method,
    uri: &Uri,
    body: &[u8],
) -> Response {
    let path = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| uri.path());
    match crate::peers::forward(base, &settings.token, method.as_str(), path, body).await {
        Ok(answer) => {
            let mut response = Response::builder()
                .status(StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY))
                .header(
                    header::CONTENT_TYPE,
                    answer
                        .content_type
                        .unwrap_or_else(|| HeaderValue::from_static("application/json")),
                )
                .header(header::CACHE_CONTROL, "no-store");
            if let Some(value) = answer.content_disposition {
                response = response.header(header::CONTENT_DISPOSITION, value);
            }
            if let Some(value) = answer.x_content_type_options {
                response = response.header(header::X_CONTENT_TYPE_OPTIONS, value);
            }
            if let Some(value) = answer.content_security_policy {
                response = response.header(header::CONTENT_SECURITY_POLICY, value);
            }
            response
                .body(Body::from(answer.body))
                .expect("peer response headers were parsed by http")
        }
        Err(why) => refused(StatusCode::BAD_GATEWAY, &format!("peer unreachable: {why}")),
    }
}

async fn forward_stream(settings: &Settings, base: &str, method: &Method, uri: &Uri) -> Response {
    let path = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| uri.path());
    match crate::peers::stream(base, &settings.token, method.as_str(), path).await {
        Ok(answer) => {
            let mut response = Response::builder()
                .status(StatusCode::from_u16(answer.status).unwrap_or(StatusCode::BAD_GATEWAY));
            if let Some(value) = answer.content_type {
                response = response.header(header::CONTENT_TYPE, value);
            }
            if let Some(value) = answer.accel_buffering {
                response = response.header("x-accel-buffering", value);
            }
            response
                .body(Body::from_stream(answer.body))
                .expect("peer response headers were parsed by http")
        }
        Err(why) => refused(StatusCode::BAD_GATEWAY, &format!("peer unreachable: {why}")),
    }
}

fn push_public_key(app: &App) -> Response {
    let Some(store) = &app.push else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "push state unavailable");
    };
    match store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .public_key()
    {
        Ok(key) => body_of(
            StatusCode::OK,
            format!(r#"{{"publicKey":{}}}"#, json::string(&key)),
        ),
        Err(why) => refused(StatusCode::INTERNAL_SERVER_ERROR, &why.to_string()),
    }
}

async fn push_write(app: &App, path: &str, body: Body) -> Response {
    if !matches!(path, "/api/push/subscribe" | "/api/push/unsubscribe") {
        return json(StatusCode::NOT_FOUND, r#"{"error":"not found"}"#);
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return refused(StatusCode::BAD_REQUEST, "bad body");
    };
    let Some(store) = &app.push else {
        return refused(StatusCode::SERVICE_UNAVAILABLE, "push state unavailable");
    };
    let mut store = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let result = if path == "/api/push/subscribe" {
        serde_json::from_slice::<crate::push::SubscriptionInput>(&bytes)
            .map(crate::push::Subscription::from)
            .map_err(|_| "bad subscription".to_string())
            .and_then(|subscription| {
                if subscription.endpoint.is_empty()
                    || subscription.p256dh.is_empty()
                    || subscription.auth.is_empty()
                {
                    return Err("endpoint, p256dh and auth required".to_string());
                }
                store.upsert(subscription).map_err(|why| why.to_string())
            })
    } else {
        serde_json::from_slice::<crate::push::Unsubscribe>(&bytes)
            .map_err(|_| "bad unsubscribe".to_string())
            .and_then(|asked| {
                if asked.endpoint.is_empty() {
                    return Err("endpoint required".to_string());
                }
                store.remove(&asked.endpoint).map_err(|why| why.to_string())
            })
    };
    match result {
        Ok(()) => body_of(StatusCode::OK, r#"{"ok":true}"#.to_string()),
        Err(why) if why.contains("required") || why.starts_with("bad ") => {
            refused(StatusCode::BAD_REQUEST, &why)
        }
        Err(why) => refused(StatusCode::INTERNAL_SERVER_ERROR, &why),
    }
}

/// Every `/api/` endpoint, asked in turn until one of them owns the path.
///
/// A chain rather than a router. Each module keeps its own paths, and all of
/// them inherit the gates the handler above has already applied; an endpoint
/// mounted with `.route(…)` would skip every one of those and no test would
/// catch it. `None` from all of them is the handler's 404 — a path nobody has
/// written yet is still gated rather than open by omission.
async fn api(settings: &Settings, uri: &Uri) -> Option<(StatusCode, String)> {
    if let Some(answered) = board::answer(settings, uri.path(), uri.query()).await {
        return Some(answered);
    }
    if let Some(answered) = session::answer(settings, uri.path(), uri.query()).await {
        return Some(answered);
    }
    crate::transcript::answer(settings, uri.path(), uri.query()).await
}

/// An answer one of the write endpoints decided on.
///
/// The status comes back as a number rather than a `StatusCode` so that
/// `crate::agent` names no HTTP type and can be driven without one.
fn answered(answered: crate::agent::Answered) -> Response {
    let status = StatusCode::from_u16(answered.status)
        .expect("the endpoints answer 200 or 400 and nothing else");
    build(
        status,
        "application/json",
        Body::from(answered.body),
        |response| response,
    )
}

/// The one-time handshake: a token in the query becomes a cookie.
fn log_in(settings: &Settings, query: &Query) -> Response {
    if !auth::authorized(query.token.as_deref(), &settings.token) {
        return json(StatusCode::UNAUTHORIZED, r#"{"error":"unauthorized"}"#);
    }
    let next = login::safe_next(query.next.as_deref().unwrap_or("/"));
    // The cookie carries the *configured* token, not the presented one. They
    // are equal by the line above, and taking the configured one means a
    // future change to how tokens are compared cannot echo attacker input.
    build(
        StatusCode::SEE_OTHER,
        "text/plain",
        Body::empty(),
        |response| {
            response
                .header(header::LOCATION, next)
                .header(header::SET_COOKIE, login::set_cookie(&settings.token))
        },
    )
}

/// Every live pane on this machine, with every id already qualified.
///
/// A tmux that could not be asked is answered as an empty list *carrying the
/// reason*, at 200 rather than 500. The panel polls this every couple of
/// seconds and has to keep rendering; what it must never do is show an empty
/// list that means "nothing needs you" when the truth is "I could not look".
///
/// **Nothing reads that field yet.** `share/app.html` checks only that `panes`
/// is an array, so today the reason reaches the journal and no further; the
/// panel learning to render it is a change to a file the Python daemon is still
/// serving, and belongs to the ticket that retires that daemon. The field is
/// here now because the alternative — adding it later — means every endpoint
/// written in between decides for itself what a failure looks like.
async fn panes(settings: &Settings, hub: &crate::hub::Hub) -> Response {
    let here = settings.peers.here().name();
    let body = match settings.tmux.panes(here).await {
        Ok(panes) => ayeaye_core::tmux::panes_body(here, &panes, None),
        Err(trouble) => {
            // On stderr as well, because that is where it is read today. The
            // panel polls, so a machine with no tmux at all writes this line
            // every couple of seconds per client: worth a rate limit once
            // something else reads the field, not worth state on `Settings`
            // while the journal is the only reader there is.
            eprintln!("ayeaye: {trouble}");
            ayeaye_core::tmux::panes_body(here, &[], Some(&trouble.to_string()))
        }
    };
    let body = ayeaye_core::overview::panes(&body, &hub.hosts());
    build(
        StatusCode::OK,
        "application/json",
        Body::from(body),
        |response| response,
    )
}

/// One pane's terminal view.
///
/// `df=1` opts into the diff protocol; its absence keeps the whole-text shape,
/// so a page cached from before the protocol existed still renders rather than
/// showing nothing.
///
/// The lease is renewed here, as a side effect of the pane being watched. That
/// is the whole shape of auto-fit: viewing the terminal *is* the request, so a
/// client that stops watching for any reason — including having ceased to exist
/// — stops renewing, and the sweeper gives the desktop its window back.
async fn terminal(settings: &Settings, query: &Query) -> Response {
    let Some(asked) = query.id.as_deref() else {
        return json(StatusCode::BAD_REQUEST, r#"{"error":"no pane"}"#);
    };
    let Some(id) = local_pane(settings, asked).await else {
        return json(StatusCode::NOT_FOUND, r#"{"error":"no such pane"}"#);
    };
    settings.fits.touch(&id);

    let captured = settings
        .tmux
        .ask(&[
            "capture-pane",
            "-p",
            // The escapes stay: the browser turns them into styled spans, and a
            // terminal view without colour is a different program's output.
            "-e",
            "-t",
            id.pane(),
            "-S",
            &format!("-{}", pane::LINES),
        ])
        .await;
    let raw = match captured {
        Ok(raw) => raw,
        // Said out loud rather than served as an empty screen. The page leaves
        // what it is showing alone when neither shape arrives, which is the
        // right thing to do about a pane nobody could look at.
        Err(trouble) => {
            eprintln!("ayeaye: {trouble}");
            return json_body(refusal(&trouble.to_string()));
        }
    };
    let (cols, rows) = grid(settings, &id).await;

    // One capture for history and screen together, not one each: the pane
    // scrolls between two calls, and a line that moved in the gap would arrive
    // twice or not at all.
    let lines = pane::lines(&raw);
    if !query.diff {
        return json_body(pane::whole_body(&pane::whole(&lines), cols, rows));
    }
    let view = pane::View::split(lines, rows);
    let diff = settings
        .pane_cache
        .lock()
        .unwrap_or_else(|held| held.into_inner())
        .diff(
            &id.qualified(),
            &view,
            cols,
            rows,
            query.hh.as_deref().unwrap_or(""),
            query.sh.as_deref().unwrap_or(""),
        );
    json_body(diff.body())
}

/// Resize a window, and take or drop the lease that holds it there.
///
/// tmux keeps one grid per pane, so the phone and the desktop cannot each have
/// their own width — resizing here reflows the window for every attached
/// client. The agent TUIs reflow cleanly, so `auto` holds the fit as a lease and
/// the desktop gets its window back the moment the phone stops watching.
async fn resize(settings: &Settings, body: Body) -> Response {
    let Ok(bytes) = axum::body::to_bytes(body, MAX_RESIZE_BODY).await else {
        return json(StatusCode::BAD_REQUEST, r#"{"error":"bad json"}"#);
    };
    // The one place this daemon is handed JSON. It is read in the shell rather
    // than in the core, which declares no dependencies and has no reader.
    let Ok(asked) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return json(StatusCode::BAD_REQUEST, r#"{"error":"bad json"}"#);
    };
    let Some(pane_id) = asked.get("pane").and_then(serde_json::Value::as_str) else {
        return json(StatusCode::BAD_REQUEST, r#"{"error":"no pane"}"#);
    };
    let Some(id) = local_pane(settings, pane_id).await else {
        return json(StatusCode::NOT_FOUND, r#"{"error":"no such pane"}"#);
    };

    if truthy(&asked, "release") {
        // End an auto-fit lease: back to the recorded pre-fit state.
        let restored = settings.fits.release(&settings.tmux, &id).await;
        return json_body(format!("{{\"ok\":true,\"restored\":{restored}}}"));
    }
    if truthy(&asked, "restore") {
        // The manual escape hatch: drop any lease and hand sizing back to tmux
        // outright, whatever the window was before.
        settings.fits.forget(&settings.tmux, &id).await;
        return json(StatusCode::OK, r#"{"ok":true,"restored":true}"#);
    }

    let (Some(cols), Some(rows)) = (number(&asked, "cols"), number(&asked, "rows")) else {
        return json(StatusCode::BAD_REQUEST, r#"{"error":"bad size"}"#);
    };
    let (cols, rows) = ayeaye_core::fit::clamp(cols, rows);
    if truthy(&asked, "auto") {
        // Before the resize, or the state recorded as "what this window was" is
        // the size the resize is about to give it.
        settings.fits.acquire(&settings.tmux, &id).await;
    }
    crate::fit::resize(&settings.tmux, id.pane(), cols, rows).await;
    json_body(format!("{{\"ok\":true,\"cols\":{cols},\"rows\":{rows}}}"))
}

/// The largest resize body this server will read.
///
/// A resize is five short fields. The limit is here because `to_bytes` needs
/// one, and because a request that is not a resize should be refused by its size
/// before it is parsed. Tighter than [`MAX_BODY`], which matches the daemon's
/// own limit for bodies that can legitimately carry a dictated sentence.
const MAX_RESIZE_BODY: usize = 64 * 1024;

/// A pane on *this* machine that is really in the pane list.
///
/// Three refusals in one, and all three matter:
///
/// - the id is un-qualified through the registry, because `share/app.html` holds
///   `host/pane` ids and hands them straight back;
/// - a peer's pane is not this machine's to capture — the transport for that is
///   the multi-host milestone's;
/// - and **membership, not syntax**, is the defence against a forged target.
///   `PaneId` only says an id *could* live in a qualified id.
///
/// The membership check is a **hardening, not a port**: `bin/ayeaye` makes it in
/// `kill_pane` and `resolve_file_reference` and does not make it on `/api/pane`
/// or `/api/resize` at all. It is needed here because these ids are qualified
/// and arrive from a client, and because the pane list already hides the panes
/// the panel must never offer as targets — a `_`-prefixed scratch session, and a
/// pane `remain-on-exit` has left dead. Those two are consequently 404 here and
/// capturable from the daemon, which is the divergence this buys.
///
/// It costs one `list-panes` per poll — three tmux calls where the daemon makes
/// two. The alternative is re-deriving the "not a scratch session, not dead"
/// rule a second time inside a `display-message` format, and two spellings of
/// one rule drift.
pub(crate) async fn local_pane(settings: &Settings, asked: &str) -> Option<PaneId> {
    let (peer, id) = settings.peers.route(asked).ok()?;
    if !peer.is_here() {
        return None;
    }
    let panes = settings
        .tmux
        .panes(settings.peers.here().name())
        .await
        .ok()?;
    panes.iter().any(|pane| pane.id == id).then_some(id)
}

/// The grid this pane is drawn at, so the client can render at the width tmux
/// actually wrapped for.
///
/// A size tmux would not give is zero, which the split reads as "all screen" —
/// the answer that cannot turn a repaint into an append.
async fn grid(settings: &Settings, id: &PaneId) -> (u16, u16) {
    let said = settings
        .tmux
        .ask(&[
            "display-message",
            "-p",
            "-t",
            id.pane(),
            "#{pane_width}\t#{pane_height}",
        ])
        .await
        .unwrap_or_default();
    ayeaye_core::fit::size(&said).unwrap_or((0, 0))
}

/// Whether a field in the request means yes.
///
/// `parse_qs`-free, but the same reading the daemon's `req.get(...)` gets: the
/// page sends `true`, and anything else that is plainly not empty is taken as
/// meaning it too.
fn truthy(asked: &serde_json::Value, field: &str) -> bool {
    match asked.get(field) {
        Some(serde_json::Value::Bool(yes)) => *yes,
        Some(serde_json::Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(text)) => !text.is_empty(),
        _ => false,
    }
}

/// A number in the request, or `None` if there is something there that is not
/// one.
///
/// A field that is missing is zero, which clamps to the smallest allowed size —
/// that is `req.get("cols", 0)`, and it means a client that forgot a field gets
/// a usable window rather than an error. A field carrying something that is not
/// a number is a different thing entirely and is refused.
fn number(asked: &serde_json::Value, field: &str) -> Option<i64> {
    match asked.get(field) {
        None | Some(serde_json::Value::Null) => Some(0),
        Some(serde_json::Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Some(serde_json::Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

/// What this server says when it could not look.
///
/// Escaped, because the reason is whatever tmux wrote and a quote in it would
/// otherwise end the string that carries it.
fn refusal(why: &str) -> String {
    format!("{{\"error\":{}}}", ayeaye_core::json::string(why))
}

/// A JSON body this server built at runtime.
fn json_body(text: String) -> Response {
    build(
        StatusCode::OK,
        "application/json",
        Body::from(text),
        |response| response,
    )
}

/// One pane's transcript as server-sent events: backlog, then live rows.
///
/// A pane with no session behind it — including no pane named at all — is the
/// daemon's 404 `{"kind":null}`, so the panel can tell "not an agent" from a
/// broken server without parsing an error string.
///
/// The success response is the one body in this server that never ends: no
/// Content-Length, the frames written as they happen, and the connection is
/// the lifetime. `X-Accel-Buffering: no` is for the proxy in front — a
/// buffered event stream is a transcript that arrives when the conversation
/// is over. The daemon sends `Cache-Control: no-cache` here; this server
/// keeps its blanket `no-store`, which refuses strictly more caching.
async fn stream(settings: &Settings, query: &Query) -> Response {
    let found = match query.pane.as_deref() {
        Some(pane) => crate::session::resolve(settings, pane).await,
        None => None,
    };
    let Some(found) = found else {
        return json(StatusCode::NOT_FOUND, r#"{"kind":null}"#);
    };
    streaming(crate::transcript::frames(
        found.kind,
        found.id,
        found.path,
        crate::transcript::backlog_limit(|name| std::env::var(name).ok()),
        crate::transcript::POLL,
        None,
    ))
}

/// The event-stream response around an already-running tail.
///
/// Split from [`stream`] so the response's shape — the content type, the
/// unbuffered-proxy header, and above all the *absence* of a Content-Length —
/// is a fact a test can hold without a session to stream. The body's length
/// is unknown by construction, which is what keeps hyper from ever writing
/// one: the stream ends when the connection does.
fn streaming(frames: crate::transcript::Frames) -> Response {
    event_stream(frames)
}

/// The overview as server-sent snapshots, with the same transport properties
/// as a transcript stream.
fn events(settings: Arc<Settings>, hub: Arc<crate::hub::Hub>) -> Response {
    event_stream(crate::overview::frames(settings, hub))
}

fn event_stream(
    frames: impl futures_core::Stream<Item = Result<String, std::convert::Infallible>> + Send + 'static,
) -> Response {
    build(
        StatusCode::OK,
        "text/event-stream",
        Body::from_stream(frames),
        |response| response.header("x-accel-buffering", "no"),
    )
}

/// The question one pane is stopped on, or a null prompt.
///
/// Cheap enough for the transcript view to poll every few seconds, so a
/// permission prompt is answerable from there without paying for a full
/// overview scan. **Two tmux calls and not one**, which is where it differs
/// from the daemon: `bin/ayeaye` runs the capture and nothing else, and pays
/// for that by having no idea whether the pane it captured is one of ours.
/// A list and a capture per poll is what membership costs on a read, and it
/// is worth it — without it this endpoint reads any pane on the machine,
/// including the floating scratch sessions the panel deliberately hides.
///
/// A pane that is not in the list is a null prompt rather than a refusal, and
/// that is the daemon's answer too. It is not the "I could not look" case: we
/// looked, at the pane list, and the pane is not there — so there is no
/// question on it, definitely. `share/app.html`'s `pollPrompt` keeps its last
/// card on a failed request, so refusing here would leave a dead pane's
/// question on screen for as long as the view stayed open.
async fn asked(settings: &Settings, qualified: &str) -> Response {
    let pane = match pane_of(settings, qualified).await {
        Ok(pane) => pane,
        Err(NotAPane::Refused(refusal)) => return refusal,
        Err(NotAPane::NotThere) => return body_of(StatusCode::OK, prompt::body(None)),
    };
    match settings.tmux.capture(&pane).await {
        Ok(screen) => body_of(StatusCode::OK, prompt::body(prompt::read(&screen).as_ref())),
        // Not a null prompt. "There is no question here" and "I could not look"
        // are opposite answers, and answering the second as the first is the
        // failure this whole endpoint exists to prevent: the card would read
        // `working` while the pane sat stopped, which is what happened for half
        // an hour and is why these fixtures exist.
        Err(trouble) => refused(StatusCode::INTERNAL_SERVER_ERROR, &trouble.to_string()),
    }
}

/// Press one key in one pane.
///
/// A digit is sent on its own and never with Enter: claude's multi-select uses
/// digits to toggle checkboxes and Enter to submit, so pairing them toggled and
/// submitted in a single tap. Confirming is always a second act — which is also
/// what you want from a remote that can approve `git restore`.
async fn answer(settings: &Settings, body: Body) -> Response {
    let asked = match read_body(body).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let pane = match pane_of(settings, text_of(&asked, "pane")).await {
        Ok(pane) => pane,
        Err(why) => return why.refusal(),
    };
    let named = text_of(&asked, "key");
    let Some(key) = prompt::press(named) else {
        return refused(StatusCode::BAD_REQUEST, "bad key");
    };
    // The verdict is recomputed here, from a fresh capture, rather than taken
    // from anything the request carries: a client that could hand this
    // endpoint its own "safe to press" would not need the gate at all. See
    // `desk_gate_for_answer`.
    if from_voice(&asked)
        && let Some(refusal) = desk_gate_for_answer(settings, &pane).await
    {
        return refusal;
    }
    match settings.tmux.press(&pane, key).await {
        Ok(()) => body_of(
            StatusCode::OK,
            format!(r#"{{"ok":true,"sent":{}}}"#, json::string(named)),
        ),
        Err(trouble) => refused(StatusCode::INTERNAL_SERVER_ERROR, &trouble.to_string()),
    }
}

/// Type some text into one pane, and submit it only if asked to.
async fn send(settings: &Settings, body: Body) -> Response {
    let asked = match read_body(body).await {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let named = text_of(&asked, "pane");
    let text = text_of(&asked, "text");
    if named.trim().is_empty() || text.is_empty() {
        return refused(StatusCode::BAD_REQUEST, "pane and text required");
    }
    let pane = match pane_of(settings, named).await {
        Ok(pane) => pane,
        Err(why) => return why.refusal(),
    };
    // The newline check is the acceptance criterion, not a hardening: typing
    // sends text *without* submitting it, and a newline in the text is a submit
    // the caller did not ask for and the user never saw.
    let Some(text) = prompt::typed(text) else {
        return refused(
            StatusCode::BAD_REQUEST,
            "text cannot carry control characters",
        );
    };
    // Same recomputed verdict as `/api/answer`, and the same reason: a
    // request cannot be trusted to declare its own text safe to type. See
    // `desk_gate_for_send` for the one way this gate differs from that one.
    if from_voice(&asked)
        && let Some(refusal) = desk_gate_for_send(settings, &pane).await
    {
        return refusal;
    }
    if let Err(trouble) = settings.tmux.type_text(&pane, text).await {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, &trouble.to_string());
    }
    if asked.get("enter").is_some_and(json::Value::truthy)
        && let Err(trouble) = settings.tmux.submit(&pane).await
    {
        return refused(StatusCode::INTERNAL_SERVER_ERROR, &trouble.to_string());
    }
    body_of(StatusCode::OK, r#"{"ok":true}"#.to_string())
}

/// Whether this request declared itself spoken into a phone rather than
/// typed at a desk.
///
/// Exactly `"origin":"voice"`, and nothing softer: a body that leaves the
/// field out, misspells it, or sends any other value is not voice-originated
/// and takes today's path unchanged, byte for byte. No existing client says
/// this — the field is new — so nothing that ships today is affected, and
/// nothing a client fails to send can accidentally *widen* what voice may
/// do.
fn from_voice(asked: &json::Value) -> bool {
    text_of(asked, "origin") == "voice"
}

/// What a voice-originated write finds when it looks at a pane's screen
/// before acting on it: whether there is even a readable prompt there, and
/// if so, how risky it is.
///
/// `/api/answer` and `/api/send` disagree about what an unreadable screen or
/// one with no prompt on it should mean — pressing a key only makes sense
/// *at* a prompt, but typing a sentence with no prompt in front of it is
/// ordinary dictated chat — so this stops at the fact and leaves the verdict
/// to each endpoint's own gate below, rather than answering with a
/// [`Response`] of its own.
enum Screen {
    /// The capture itself failed. Neither endpoint can say anything about a
    /// screen it never managed to look at.
    Unreadable,
    /// A screen [`prompt::read`] found no prompt on.
    NoPrompt,
    /// A prompt, already classified.
    Prompt(Verdict),
}

async fn screen_of(settings: &Settings, pane: &Pane) -> Screen {
    match settings.tmux.capture(pane).await {
        Err(_) => Screen::Unreadable,
        Ok(raw) => match prompt::read(&raw) {
            Some(found) => Screen::Prompt(risk::classify(&found)),
            None => Screen::NoPrompt,
        },
    }
}

/// The refusal a voice-originated `/api/answer` earns before it presses
/// anything, or `None` if it may proceed.
///
/// Every branch here is a refusal to press, and that is deliberate: a prompt
/// this endpoint could not even look at, no prompt on screen at all — the
/// refusal bias `ayeaye_core::risk` documents on itself, "over-conservative
/// is the failure mode this module is allowed to have" — or a prompt
/// [`risk::classify`] read straight off the same capture and put in the
/// `desk` bin. The verdict is never taken from the request, because a
/// request that could tell this endpoint its own answer was safe would make
/// the gate decorative rather than a gate.
async fn desk_gate_for_answer(settings: &Settings, pane: &Pane) -> Option<Response> {
    match screen_of(settings, pane).await {
        Screen::Unreadable => Some(refused(
            StatusCode::FORBIDDEN,
            "desk-only: could not look at the screen to answer by voice",
        )),
        Screen::NoPrompt => Some(refused(
            StatusCode::FORBIDDEN,
            "desk-only: no prompt on screen to answer by voice",
        )),
        Screen::Prompt(Verdict::Desk) => Some(refused(
            StatusCode::FORBIDDEN,
            "desk-only: this prompt cannot be answered by voice",
        )),
        Screen::Prompt(Verdict::Voice | Verdict::Confirm) => None,
    }
}

/// The refusal a voice-originated `/api/send` earns before it types
/// anything, or `None` if it may proceed.
///
/// Deliberately not [`desk_gate_for_answer`]'s gate: a screen with no prompt
/// on it is not this endpoint's business to refuse. Typing with nothing to
/// answer in front of it is dictated chat, not an answer to a prompt — a
/// pane can always be talked to, whether or not anything is asking it a
/// question — so `Screen::NoPrompt` proceeds here where it refuses in
/// `/api/answer`. That asymmetry is the one difference between the two
/// gates and is intentional rather than an oversight to reconcile.
///
/// `Verdict::Confirm` is the one case this gate refuses that `NoPrompt`
/// does not: a confirm-class prompt on the fresh capture is exactly the
/// screen the client's own confirm read-back cycle exists to handle as an
/// answer, not as a place to type dictated text. A raw send arriving here
/// anyway means the client acted on a snapshot that predates the prompt —
/// the read-back never happened — and typing into a confirm prompt with no
/// read-back is precisely what the confirm tier was built to prevent.
async fn desk_gate_for_send(settings: &Settings, pane: &Pane) -> Option<Response> {
    match screen_of(settings, pane).await {
        Screen::Unreadable => Some(refused(
            StatusCode::FORBIDDEN,
            "desk-only: could not look at the screen before typing by voice",
        )),
        Screen::Prompt(Verdict::Desk) => Some(refused(
            StatusCode::FORBIDDEN,
            "desk-only: this prompt cannot be answered by voice",
        )),
        Screen::Prompt(Verdict::Confirm) => Some(refused(
            StatusCode::FORBIDDEN,
            "confirm-first: a confirmation prompt is on screen and nothing was typed, answer it first",
        )),
        Screen::NoPrompt | Screen::Prompt(Verdict::Voice) => None,
    }
}

/// A clip of audio, transcribed and cleaned up.
///
/// The answer is `{"raw": …, "final": …}`, which is the shape `share/app.html`
/// reads and cannot be changed: it takes `final` for the draft and compares it
/// against `raw` to decide whether to say "cleaned up". **This endpoint does not
/// type anything.** The page shows the draft, and the person sends it with
/// `/api/send`, which is the review step the whole feature is built around —
/// nothing dictated reaches a terminal without somebody looking at it first.
///
/// The capability probe comes first, so a server that cannot dictate says so
/// before it spends a process on the clip. That is `bin/ayeaye`'s order too.
///
/// A pane that is not this machine's is no vocabulary rather than a refusal. The
/// names are an improvement to the spelling; losing them must not cost the
/// dictation, and a client asking about somebody else's pane still gets its
/// words.
async fn dictate(settings: &Settings, query: &Query, body: Body) -> Response {
    let capability = settings.voice.probe().await;
    if !capability.ok() {
        return body_of(
            StatusCode::SERVICE_UNAVAILABLE,
            dictation::Outcome::Unavailable(
                capability
                    .why()
                    .unwrap_or_else(|| "voice is not available".to_string()),
            )
            .body(),
        );
    }

    let Ok(clip) = axum::body::to_bytes(body, MAX_AUDIO_BODY).await else {
        return refused(StatusCode::BAD_REQUEST, "bad body");
    };
    if clip.is_empty() {
        return refused(StatusCode::BAD_REQUEST, "no audio");
    }

    // The daemon's default, and the one the page sends when it cannot tell what
    // the browser recorded in.
    let ext = query.ext.as_deref().unwrap_or("webm");
    let names = pane_vocabulary(settings, query.pane.as_deref().unwrap_or("")).await;

    let outcome = settings.voice.dictate(&clip, ext, &names).await;
    // On stderr, because that is where a dictation's history is read today and
    // because telling a bad microphone from a bad transcription from a bad
    // rewrite is the whole reason `bin/voice-dictate` writes one line each.
    eprintln!("ayeaye: dictation: {}", outcome.why());
    body_of(status_of(&outcome), outcome.body())
}

/// What a dictation answers with.
///
/// Silence and "nothing recognised" are 200, and that is the daemon's answer
/// too: nobody spoke is a fact about the room rather than a fault in the
/// request, and the page draws the `error` field either way.
fn status_of(outcome: &dictation::Outcome) -> StatusCode {
    match outcome {
        dictation::Outcome::Heard { .. }
        | dictation::Outcome::Silence { .. }
        | dictation::Outcome::Empty { .. } => StatusCode::OK,
        dictation::Outcome::Undecodable(_) => StatusCode::BAD_REQUEST,
        dictation::Outcome::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// The identifiers on a pane's screen, or nothing at all.
///
/// Nothing is a legitimate answer at every step — no pane named, a pane on
/// another machine, a pane that has gone, a tmux that would not answer — and
/// every one of them is the same answer here, because a hint that could not be
/// gathered is a hint the model does without.
///
/// Public so the suite can watch it against a tmux of its own. The dictation it
/// feeds needs a loaded speech model to observe from the outside, and the thing
/// worth proving here — that a real capture becomes the names on it, and that a
/// pane this machine does not list contributes none — needs no model at all.
pub async fn pane_vocabulary(settings: &Settings, qualified: &str) -> String {
    if qualified.trim().is_empty() {
        return String::new();
    }
    if let Some(base) = remote(settings, qualified) {
        let query = format!(
            "/api/pane?{}",
            form_urlencoded::Serializer::new(String::new())
                .append_pair("id", qualified)
                .finish()
        );
        let Ok(answer) = crate::peers::forward(base, &settings.token, "GET", &query, &[]).await
        else {
            return String::new();
        };
        if answer.status != StatusCode::OK.as_u16() {
            return String::new();
        }
        let captured = core::str::from_utf8(&answer.body)
            .ok()
            .and_then(|body| json::parse(body).ok())
            .and_then(|body| {
                body.get("text")
                    .and_then(json::Value::text)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        return vocab::on_screen(&captured);
    }
    let Some(id) = local_pane(settings, qualified).await else {
        return String::new();
    };
    let captured = settings
        .tmux
        .ask(&[
            "capture-pane",
            "-p",
            "-t",
            id.pane(),
            "-S",
            &format!("-{}", vocab::LINES),
        ])
        .await
        .unwrap_or_default();
    vocab::on_screen(&captured)
}

/// The live pane this id names, or the refusal to send.
///
/// **Membership, not syntax.** The id is compared against the list tmux has just
/// reported, and nothing about its shape is trusted to stand in for that: a
/// well-formed id for a pane that is not there is exactly what a forged one
/// looks like. Every caller below sends keys to somebody's terminal, so this is
/// the one check between a request and that terminal.
///
/// It is also what refuses another machine's pane, without a second rule: the
/// only list this can read is this machine's, and an id qualified with a
/// different host is not in it. When there is a transport to read another
/// machine's list over, this function grows the route and its callers do not
/// change — which is the whole reason ids are qualified.
async fn pane_of(settings: &Settings, qualified: &str) -> Result<Pane, NotAPane> {
    if qualified.trim().is_empty() {
        return Err(NotAPane::Refused(refused(
            StatusCode::BAD_REQUEST,
            "no pane",
        )));
    }
    let here = settings.peers.here().name();
    let panes = match settings.tmux.panes(here).await {
        Ok(panes) => panes,
        // Refused rather than treated as "not a pane". A tmux that could not be
        // asked knows nothing about whether this pane exists, and answering "no
        // such pane" would be this server stating something it does not know.
        Err(trouble) => {
            eprintln!("ayeaye: {trouble}");
            return Err(NotAPane::Refused(refused(
                StatusCode::INTERNAL_SERVER_ERROR,
                &trouble.to_string(),
            )));
        }
    };
    panes
        .into_iter()
        // Compared as issued, byte for byte. Not trimmed, not normalised: this
        // server wrote the id the client is handing back, so an id that differs
        // from one of ours by so much as a trailing tab is one somebody else
        // wrote, and every rule that "tidies" it before comparing is a rule that
        // has to agree with tmux's own target parsing to be safe.
        .find(|pane| pane.id.qualified() == qualified)
        // Deliberately the same answer for a forged id, a stale one, and one
        // naming another machine. Saying which it was would tell whoever is
        // guessing how to guess better, and there is nothing a caller does
        // differently between the three.
        .ok_or(NotAPane::NotThere)
}

/// Why there is no pane to act on.
///
/// Two cases rather than one response, because the read route and the write
/// routes disagree about only this: a pane that is not there has no question
/// on it, which is an answer, and it cannot be typed into, which is a refusal.
enum NotAPane {
    /// Nothing was named, or tmux could not be asked at all. Already an answer.
    Refused(Response),
    /// An id that is not in the list tmux just gave us.
    NotThere,
}

impl NotAPane {
    /// What a route that was going to *write* answers.
    fn refusal(self) -> Response {
        match self {
            NotAPane::Refused(response) => response,
            NotAPane::NotThere => refused(StatusCode::BAD_REQUEST, "no such pane"),
        }
    }
}

/// The request body, read at last and parsed.
///
/// Below every gate, so a cross-site write is refused without a byte of its
/// body being read, and bounded, so a client that announced a gigabyte is not
/// given one.
/// The request body as bytes, read below every gate and bounded.
///
/// The `Body` is taken unread by `handle` so a refused write costs nothing;
/// this is the one place that drains it, and the endpoints that want raw bytes
/// rather than a parsed value call it directly.
async fn body_bytes(body: Body) -> Result<axum::body::Bytes, Response> {
    axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| refused(StatusCode::BAD_REQUEST, "bad body"))
}

async fn read_body(body: Body) -> Result<json::Value, Response> {
    let bytes = axum::body::to_bytes(body, MAX_BODY)
        .await
        .map_err(|_| refused(StatusCode::BAD_REQUEST, "bad body"))?;
    let text =
        core::str::from_utf8(&bytes).map_err(|_| refused(StatusCode::BAD_REQUEST, "bad json"))?;
    json::parse(text).map_err(|_| refused(StatusCode::BAD_REQUEST, "bad json"))
}

/// One member of a request body, as the string it has to be.
///
/// A member that is missing, null, or any other kind of value reads as the
/// empty string, which every caller here goes on to refuse. Not coerced: the
/// daemon writes `str(req.get("key", ""))`, so `{"key": 1}` answers a prompt
/// there and is a bad key here. That is a divergence, and the safe direction
/// of one — `share/app.html` sends the string it read out of this server's
/// own answer, so nothing that ships is affected.
fn text_of<'a>(body: &'a json::Value, name: &str) -> &'a str {
    body.get(name).and_then(json::Value::text).unwrap_or("")
}

/// One refusal, in the shape every `/api/` error takes: `{"error": "…"}`.
fn refused(status: StatusCode, why: &str) -> Response {
    body_of(status, format!(r#"{{"error":{}}}"#, json::string(why)))
}

/// A JSON answer that had to be built rather than written out.
fn body_of(status: StatusCode, text: String) -> Response {
    build(status, "application/json", Body::from(text), |response| {
        response
    })
}

/// One tracked file's preview, whichever of its shapes it took.
///
/// The image headers are the daemon's, to the letter. `nosniff` because the
/// bytes are whatever is in somebody's repository and the label must be
/// believed over the content; `inline` so a download manager does not treat a
/// preview as a delivery; and for SVG — an image that is also a document that
/// can carry script — a `Content-Security-Policy` that sandboxes it into
/// inertness.
async fn preview(settings: &Settings, pane: &str, path: &str, line: &str) -> Response {
    match crate::files::preview(settings, pane, path, line).await {
        crate::files::Preview::Json(status, body) => body_of(status, body),
        crate::files::Preview::Bytes {
            content_type,
            body,
            svg,
        } => build(StatusCode::OK, content_type, Body::from(body), |response| {
            let response = response
                .header(header::CONTENT_DISPOSITION, "inline")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
            if svg {
                response.header(
                    header::CONTENT_SECURITY_POLICY,
                    "sandbox; default-src 'none'",
                )
            } else {
                response
            }
        }),
    }
}

/// A file compiled into the binary.
fn serve_asset(asset: Asset) -> Response {
    match assets::bytes(asset.file) {
        Some(bytes) => build(
            StatusCode::OK,
            asset.content_type,
            Body::from(bytes),
            |response| {
                if asset.file == route::SERVICE_WORKER_FILE {
                    response.header("Service-Worker-Allowed", "/")
                } else {
                    response
                }
            },
        ),
        // Unreachable while `tests/assets.rs` passes — it asserts every file
        // the route table names is embedded. Answered rather than panicked
        // because a 500 on one icon should not take the process down.
        None => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":"missing asset"}"#,
        ),
    }
}

fn json(status: StatusCode, body: &'static str) -> Response {
    build(status, "application/json", Body::from(body), |r| r)
}

/// The same, for a body that was assembled rather than written out.
fn json_owned(status: StatusCode, body: String) -> Response {
    build(status, "application/json", Body::from(body), |r| r)
}

/// Every response goes through here, so every response carries `no-store`.
///
/// The pages and the API both describe live state; a cached one is a lie about
/// a pane, which is exactly the daemon's reasoning for setting it on all of
/// them rather than picking.
fn build(
    status: StatusCode,
    content_type: &str,
    body: Body,
    extra: impl FnOnce(axum::http::response::Builder) -> axum::http::response::Builder,
) -> Response {
    let response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store");
    extra(response)
        .body(body)
        .expect("the headers this server sets are always valid")
}

fn header_str<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// The `Origin:` header, told apart from a request that carries none.
///
/// Not `header_str`: for `Origin`, "not there" is the branch that *allows* —
/// a non-browser client sends no Origin and is judged by its token instead —
/// so a header that arrived with bytes `to_str` cannot render must not come
/// back as `None`. `Origin::Unreadable` is what carries that difference into
/// the gate, which refuses it.
fn presented_origin(headers: &HeaderMap) -> Origin<'_> {
    match headers.get(header::ORIGIN) {
        None => Origin::Absent,
        Some(value) => value.to_str().map_or(Origin::Unreadable, Origin::Value),
    }
}

/// The query parameters this server reads.
///
/// Percent-decoded, and `+` read as a space, because that is what the daemon's
/// `parse_qs` does — and a `next` compared before decoding is a check looking
/// at different text than the browser will follow. Blank values are dropped,
/// also matching `parse_qs`, so `/?token=` is the app rather than a login that
/// could only fail.
struct Query {
    token: Option<String>,
    next: Option<String>,
    /// The qualified pane id the terminal view is about.
    id: Option<String>,
    /// `df=1`: whether the client speaks the diff protocol.
    diff: bool,
    /// The token naming the history window the client says it holds.
    hh: Option<String>,
    /// The token naming the screen it says it holds.
    sh: Option<String>,
    pane: Option<String>,
    /// The picker's search term.
    q: Option<String>,
    /// The machine whose project picker or spawn endpoint is wanted.
    host: Option<String>,
    /// The container the clip is in, as the recorder named it.
    ext: Option<String>,
    /// The tracked path a preview is about.
    path: Option<String>,
    /// The line a preview should centre on, still text: the validation is the
    /// endpoint's, and it distinguishes "absent" from "nonsense".
    line: Option<String>,
}

impl Query {
    fn of(raw: Option<&str>) -> Query {
        let mut query = Query {
            token: None,
            next: None,
            id: None,
            diff: false,
            hh: None,
            sh: None,
            pane: None,
            q: None,
            host: None,
            ext: None,
            path: None,
            line: None,
        };
        for (key, value) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
            if value.is_empty() {
                continue;
            }
            // First occurrence wins, as `parse_qs(...)[0]` does.
            match key.as_ref() {
                "token" if query.token.is_none() => query.token = Some(value.into_owned()),
                "next" if query.next.is_none() => query.next = Some(value.into_owned()),
                "id" if query.id.is_none() => query.id = Some(value.into_owned()),
                // Presence, not value: the daemon reads `q.get("df")` for truth
                // and the page only ever sends `df=1`.
                "df" => query.diff = true,
                "hh" if query.hh.is_none() => query.hh = Some(value.into_owned()),
                "sh" if query.sh.is_none() => query.sh = Some(value.into_owned()),
                "pane" if query.pane.is_none() => query.pane = Some(value.into_owned()),
                "q" if query.q.is_none() => query.q = Some(value.into_owned()),
                "host" if query.host.is_none() => query.host = Some(value.into_owned()),
                "ext" if query.ext.is_none() => query.ext = Some(value.into_owned()),
                "path" if query.path.is_none() => query.path = Some(value.into_owned()),
                "line" if query.line.is_none() => query.line = Some(value.into_owned()),
                _ => {}
            }
        }
        query
    }
}

#[cfg(test)]
mod tests {
    use super::{App, event_stream, handle, streaming};
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn peer_settings(base: &str) -> Arc<crate::config::Settings> {
        Arc::new(
            crate::config::Settings::resolve(
                &[],
                |name| match name {
                    "NAME" => Some("hub".into()),
                    "PEERS" => Some(format!("spoke={base}")),
                    _ => None,
                },
                "shared-secret".into(),
                None,
                crate::cliban::Cliban::new("/nonexistent/cliban".into()),
                Arc::new(crate::dictate::Voice::new(
                    ayeaye_core::model::settings::ModelSettings::resolve(|_| None, "")
                        .expect("defaults resolve"),
                    ayeaye_core::cleanup::Policy::default(),
                    "nonexistent-converter".into(),
                    crate::swap::Swap::at("127.0.0.1:1").expect("valid unused address"),
                )),
                ayeaye_core::notify::wanted(ayeaye_core::notify::DEFAULT_STATES),
            )
            .expect("test settings resolve"),
        )
    }

    fn authenticated_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8911"));
        headers.insert(
            ayeaye_core::http::auth::TOKEN_HEADER,
            HeaderValue::from_static("shared-secret"),
        );
        headers
    }

    async fn authenticated_body(app: App, path: &str) -> String {
        let response = handle(
            State(app),
            Method::GET,
            path.parse().expect("a public API path"),
            authenticated_headers(),
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), 32 * 1024)
                .await
                .expect("an API body")
                .to_vec(),
        )
        .expect("JSON is text")
    }

    #[test]
    fn overview_host_grouping_uses_ascii_identity() {
        let source = include_str!("../../../share/app.html");
        let start = source
            .find("function sameHost")
            .expect("the app has one host identity helper");
        let end = source[start..].find("\n}").expect("the helper ends") + 2;
        let helper = &source[start..start + end];
        let harness = format!(
            r#"{helper}
if (!sameHost('SPOKE', 'spoke') || sameHost('Å', 'å')) throw new Error('ASCII fold');
const groups = ['Å', 'å', 'SPOKE'].map(host =>
  ['Å/%1', 'å/%2', 'spoke/%3'].filter(pane => sameHost(pane.split('/', 1)[0], host)));
if (JSON.stringify(groups) !== JSON.stringify([['Å/%1'], ['å/%2'], ['spoke/%3']])) throw new Error('misattributed pane');"#
        );
        let status = Command::new("node")
            .args(["-e", &harness])
            .status()
            .expect("Node runs the shipped overview host grouping");
        assert!(status.success());
    }

    #[test]
    fn browser_host_picker_and_remote_spawn_follow_shipped_state_transitions() {
        let source = include_str!("../../../share/app.html");
        let function = |start, end| {
            let start = source.find(start).expect("shipped function starts");
            let end = source[start..].find(end).expect("shipped function ends");
            &source[start..start + end]
        };
        let same_host = function("function sameHost", "\n\nasync function loadOverview");
        let overview = function("async function loadOverview", "\n\n// ---- swipe-to-kill");
        let projects = function("async function loadProjects", "\n\nasync function spawn");
        let spawn = function("async function spawn", "\n\nfunction togglePicker");
        let harness = format!(
            r#"let overviewHost='', overviewHosts=[], pqSeq=0, agent='codex', sel=null;
let panes=[], buttons=[];
const elements={{
  phost: {{value:'', replaceChildren(...children){{this.children=children; this.value=children[0]?.value||'';}}}},
  ovstatus: {{textContent:''}}, ovlist: {{innerHTML:'', appendChild(){{}}}},
  pq: {{value:'aye'}}, plist: {{innerHTML:'', appendChild(button){{buttons.push(button);}}}}
}};
const $ = id => elements[id.slice(1)];
const document = {{createElement: tag => ({{tag, value:'', textContent:'', className:'',
  dataset:{{}}, style:{{}}, classList:{{add(){{}},toggle(){{}}}}, setAttribute(){{}},
  appendChild(){{}}, querySelector(){{return {{textContent:''}};}} }})}};
let calls=[];
const replies=[];
const fetch = async (url, options) => {{ calls.push([url, options]); return {{status:200, json:async()=>replies.shift()}}; }};
const esc=x=>x, msg=()=>{{}}, togglePicker=()=>{{}}, syncTarget=()=>calls.push(['target']),
  loadOut=()=>calls.push(['out']), loadSession=async()=>calls.push(['session']),
  setMode=mode=>calls.push(['mode',mode]);
{same_host}
{overview}
{projects}
{spawn}
(async()=>{{
  replies.push({{host:'hub', hosts:[{{host:'hub'}},{{host:'spoke'}}], panes:[]}});
  await loadOverview();
  if(elements.phost.value !== 'hub') throw new Error('picker did not default local');
  elements.phost.value='spoke';
  replies.push({{projects:[{{dir:'/work', session:'work', short:'work', exists:false}}]}});
  await loadProjects();
  if(calls.at(-1)[0] !== '/api/projects?q=aye&host=spoke') throw new Error('project request not scoped');
  elements.phost.value='hub';
  replies.push({{pane:'spoke/%9', session:'work', created:'session'}});
  loadPanes=async()=>{{ await new Promise(resolve=>setTimeout(resolve, 5)); sel=null; }};
  await buttons[0].onclick();
  const request=JSON.parse(calls.find(call=>call[0]==='/api/spawn')[1].body);
  if(request.host !== 'spoke' || sel !== 'spoke/%9') throw new Error('project escaped its result host');
  if(!calls.some(call=>call[0]==='session') || !calls.some(call=>call[0]==='mode' && call[1]==='term'))
    throw new Error('spawn did not open session');
}})().catch(error=>{{console.error(error); process.exitCode=1;}});"#
        );
        let status = Command::new("node")
            .args(["-e", &harness])
            .status()
            .expect("Node runs the shipped browser state transitions");
        assert!(status.success());
    }

    #[tokio::test]
    async fn unknown_project_host_is_refused() {
        let response = handle(
            State(App::over(peer_settings("http://127.0.0.1:1/"))),
            Method::GET,
            "/api/projects?host=missing".parse().unwrap(),
            authenticated_headers(),
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap(),
            r#"{"error":"unknown host"}"#
        );
    }

    #[tokio::test]
    async fn a_spoke_event_snapshot_reaches_both_public_overviews_and_recovers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake spoke");
        let address = listener.local_addr().expect("fake spoke address");
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        let (second_tx, second_rx) = tokio::sync::oneshot::channel();
        let (finish_tx, finish_rx) = tokio::sync::oneshot::channel();
        let spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("hub subscribes");
            let mut request = [0; 1024];
            let read = stream.read(&mut request).await.expect("read subscription");
            let received = String::from_utf8_lossy(&request[..read]);
            assert!(received.starts_with("GET /api/events HTTP/1.1\r\n"));
            assert!(received.contains("\r\nX-Voice-Token: shared-secret\r\n"));
            let first = "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%1\",\"session\":\"work\"}]}\n\n";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{first}\r\n",
                        first.len()
                    )
                    .as_bytes(),
                )
                .await
                .expect("send first snapshot");
            first_tx.send(()).expect("hub is waiting");
            drop_rx.await.expect("drop first stream");
            stream
                .write_all(b"0\r\n\r\n")
                .await
                .expect("end first stream");
            drop(stream);

            let (mut stream, _) = listener.accept().await.expect("hub reconnects");
            let read = stream.read(&mut request).await.expect("read subscription");
            let received = String::from_utf8_lossy(&request[..read]);
            assert!(received.starts_with("GET /api/events HTTP/1.1\r\n"));
            let second = "event: snapshot\ndata: {\"host\":\"spoke\",\"panes\":[{\"id\":\"spoke/%2\",\"session\":\"work\"}]}\n\n";
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n{second}\r\n",
                        second.len()
                    )
                    .as_bytes(),
                )
                .await
                .expect("send recovered snapshot");
            second_tx.send(()).expect("hub is waiting");
            finish_rx.await.expect("finish recovered stream");
        });
        let mut settings = peer_settings(&format!("http://{address}/"));
        Arc::make_mut(&mut settings).tmux =
            crate::tmux::Tmux::spelled(&["false"], Duration::from_secs(1));
        let app = App::over(Arc::clone(&settings));
        app.hub.start(settings);
        first_rx.await.expect("spoke receives subscription");
        tokio::time::timeout(Duration::from_secs(1), async {
            while app.hub.hosts()[0].panes.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("hub receives first snapshot");

        for path in ["/api/overview", "/api/panes"] {
            let body = authenticated_body(app.clone(), path).await;
            assert!(
                body.contains(r#""id":"spoke/%1","session":"work""#),
                "{path}: {body}"
            );
        }

        drop_tx.send(()).expect("spoke keeps first stream");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !app.hub.hosts()[0].panes.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("ended stream removes stale cards");
        for path in ["/api/overview", "/api/panes"] {
            let body = authenticated_body(app.clone(), path).await;
            assert!(!body.contains("spoke/%1"), "{path}: {body}");
            assert!(body.contains("peer event stream ended"), "{path}: {body}");
        }

        second_rx.await.expect("spoke receives reconnection");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !app.hub.hosts()[0]
                .panes
                .iter()
                .any(|pane| pane.contains("spoke/%2"))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("hub receives recovered snapshot");
        for path in ["/api/overview", "/api/panes"] {
            let body = authenticated_body(app.clone(), path).await;
            assert!(
                body.contains(r#""id":"spoke/%2","session":"work""#),
                "{path}: {body}"
            );
        }
        finish_tx.send(()).expect("spoke keeps recovered stream");
        spoke.await.expect("fake spoke finishes");
    }

    #[tokio::test]
    async fn remote_pane_vocabulary_is_read_as_text_without_sending_audio() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(
                request.starts_with("GET /api/pane?id=spoke%2F%257 HTTP/1.1\r\n"),
                "{request}"
            );
            assert!(request.contains("\r\nX-Voice-Token: shared-secret\r\n"));
            assert!(request.ends_with("\r\n\r\n"), "the spoke receives no body");
            let body =
                r#"{"text":"old_name\nrun parse_config.py newestThing","cols":80,"rows":24}"#;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let settings = peer_settings(&format!("http://{address}/"));

        assert_eq!(
            super::pane_vocabulary(&settings, "spoke/%7").await,
            "parse_config.py newestThing old_name"
        );
        spoke.await.unwrap();
    }

    #[tokio::test]
    async fn failed_remote_vocabulary_is_empty() {
        let settings = peer_settings("http://127.0.0.1:0");
        assert_eq!(super::pane_vocabulary(&settings, "spoke/%7").await, "");
    }

    #[tokio::test]
    async fn remote_api_requests_are_forwarded_and_their_answers_relayed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake spoke");
        let address = listener.local_addr().expect("fake spoke address");
        let requests = [
            (Method::GET, "/api/projects?q=aye&host=SPOKE", ""),
            (Method::GET, "/api/pane?id=spoke%2F%257", ""),
            (Method::GET, "/api/session?pane=spoke%2F%257", ""),
            (Method::GET, "/api/message?pane=spoke%2F%257&ref=0%3A0", ""),
            (
                Method::GET,
                "/api/files/preview?pane=spoke%2F%257&path=notes.md&line=2",
                "",
            ),
            (
                Method::POST,
                "/api/files/resolve",
                r#"{"pane":"spoke/%7","reference":"notes.md"}"#,
            ),
            (
                Method::POST,
                "/api/resize",
                r#"{"pane":"spoke/%7","cols":80,"rows":24}"#,
            ),
            (Method::GET, "/api/prompt?pane=spoke%2F%257", ""),
            (
                Method::POST,
                "/api/answer",
                r#"{"pane":"spoke/%7","answer":"yes"}"#,
            ),
            (
                Method::POST,
                "/api/send?trace=one%20two",
                r#"{"pane":"spoke/%7","text":"hello"}"#,
            ),
            (Method::POST, "/api/kill", r#"{"pane":"spoke/%7"}"#),
            (
                Method::POST,
                "/api/spawn",
                r#"{"dir":"/work","agent":"codex","host":"SPOKE"}"#,
            ),
        ];
        let spoke = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..12 {
                let (mut stream, _) = listener.accept().await.expect("hub connects");
                let mut request = Vec::new();
                loop {
                    let mut part = [0; 512];
                    let read = stream.read(&mut part).await.expect("read request");
                    assert_ne!(read, 0, "complete request arrives");
                    request.extend_from_slice(&part[..read]);
                    let Some(headers_end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..headers_end]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= headers_end + 4 + length {
                        break;
                    }
                }
                requests.push(request);
                stream
                    .write_all(b"HTTP/1.1 418 Teapot\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"from\":\"spoke\"}")
                    .await
                    .expect("answer hub");
            }
            requests
        });
        let settings = peer_settings(&format!("http://{address}/"));
        for (method, path, body) in &requests {
            let response = handle(
                State(App::over(Arc::clone(&settings))),
                method.clone(),
                path.parse().expect("valid URI"),
                authenticated_headers(),
                Body::from(*body),
            )
            .await;
            assert_eq!(response.status(), StatusCode::IM_A_TEAPOT, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json",
                "{path}"
            );
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap(),
                r#"{"from":"spoke"}"#,
                "{path}"
            );
        }
        for (request, (method, path, body)) in spoke
            .await
            .expect("fake spoke finishes")
            .into_iter()
            .zip(requests)
        {
            let request = String::from_utf8(request).expect("request is HTTP text");
            assert!(request.starts_with(&format!("{method} {path} HTTP/1.1\r\n")));
            assert!(request.contains("\r\nX-Voice-Token: shared-secret\r\n"));
            assert!(request.ends_with(body));
        }
    }

    #[tokio::test]
    async fn remote_previews_keep_their_safe_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake spoke");
        let address = listener.local_addr().expect("fake spoke address");
        let previews: [(&str, &str, &[u8], Option<&str>); 2] = [
            ("photo.png", "image/png", b"\x89PNG\r\n", None),
            (
                "drawing.svg",
                "image/svg+xml",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
                Some("sandbox; default-src 'none'"),
            ),
        ];
        let spoke = tokio::spawn(async move {
            for (path, content_type, body, policy) in previews {
                let (mut stream, _) = listener.accept().await.expect("hub connects");
                let mut request = [0; 1024];
                let read = stream.read(&mut request).await.expect("read request");
                let request = String::from_utf8_lossy(&request[..read]);
                assert!(
                    request.starts_with(&format!(
                        "GET /api/files/preview?pane=spoke%2F%257&path={path} HTTP/1.1\r\n"
                    )),
                    "{request}"
                );
                assert!(request.contains("\r\nX-Voice-Token: shared-secret\r\n"));
                let policy = policy
                    .map(|value| format!("Content-Security-Policy: {value}\r\n"))
                    .unwrap_or_default();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Disposition: inline\r\nX-Content-Type-Options: nosniff\r\n{policy}Content-Length: 999\r\nConnection: close\r\nSet-Cookie: no\r\nX-Unrelated: no\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .await
                    .expect("send headers");
                stream.write_all(body).await.expect("send preview");
            }
        });
        let settings = peer_settings(&format!("http://{address}/"));

        for (path, content_type, body, policy) in previews {
            let response = handle(
                State(App::over(Arc::clone(&settings))),
                Method::GET,
                format!("/api/files/preview?pane=spoke%2F%257&path={path}")
                    .parse()
                    .unwrap(),
                authenticated_headers(),
                Body::empty(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], content_type);
            assert_eq!(response.headers()[header::CONTENT_DISPOSITION], "inline");
            assert_eq!(
                response.headers()[header::X_CONTENT_TYPE_OPTIONS],
                "nosniff"
            );
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .and_then(|value| value.to_str().ok()),
                policy
            );
            assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
            assert!(response.headers().get(header::SET_COOKIE).is_none());
            assert!(response.headers().get("x-unrelated").is_none());
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap(),
                body
            );
        }
        spoke.await.expect("fake spoke finishes");
    }

    #[tokio::test]
    async fn local_transcript_file_routes_stay_local() {
        let mut settings = peer_settings("http://127.0.0.1:0");
        Arc::make_mut(&mut settings).tmux =
            crate::tmux::Tmux::spelled(&["false"], Duration::from_secs(1));
        for (method, path, body, status) in [
            (
                Method::GET,
                "/api/message?pane=hub%2F%257&ref=0%3A0",
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                Method::GET,
                "/api/files/preview?pane=hub%2F%257&path=notes.md",
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                Method::POST,
                "/api/files/resolve",
                r#"{"pane":"hub/%7","reference":"notes.md"}"#,
                StatusCode::OK,
            ),
        ] {
            let response = handle(
                State(App::over(Arc::clone(&settings))),
                method,
                path.parse().expect("valid URI"),
                authenticated_headers(),
                Body::from(body),
            )
            .await;
            assert_eq!(response.status(), status, "{path}");
        }
    }

    #[tokio::test]
    async fn remote_stream_reaches_the_phone_live_and_owns_the_spoke_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake spoke");
        let address = listener.local_addr().expect("fake spoke address");
        let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
        let spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("hub connects");
            let mut request = [0; 1024];
            let read = stream.read(&mut request).await.expect("read request");
            assert!(
                String::from_utf8_lossy(&request[..read])
                    .starts_with("GET /api/stream?pane=spoke%2F%257 HTTP/1.1\r\n")
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Accel-Buffering: no\r\nTransfer-Encoding: chunked\r\n\r\nD;event=first\r")
                .await
                .expect("first chunk prefix");
            stream
                .write_all(b"\ndata: first\n\n\r\n")
                .await
                .expect("first event");
            continue_rx.await.expect("phone consumed first event");
            stream
                .write_all(b"E\r\ndata: second\n\n\r\n0\r\nTrace: complete\r\n\r\n")
                .await
                .expect("second event");
        });
        let settings = peer_settings(&format!("http://{address}/"));
        let response = handle(
            State(App::over(settings)),
            Method::GET,
            "/api/stream?pane=spoke%2F%257".parse().unwrap(),
            authenticated_headers(),
            Body::empty(),
        )
        .await;
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());

        use axum::body::HttpBody as _;
        let mut body = response.into_body();
        let mut first = Vec::new();
        while first.len() < b"data: first\n\n".len() {
            first.extend_from_slice(
                &std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx))
                    .await
                    .expect("first frame")
                    .expect("read first frame")
                    .into_data()
                    .expect("data frame"),
            );
        }
        assert_eq!(first, b"data: first\n\n");
        continue_tx.send(()).unwrap();
        let rest = axum::body::to_bytes(body, 1024).await.expect("spoke EOF");
        assert_eq!(rest, "data: second\n\n");
        spoke.await.expect("spoke finished");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let disconnected = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            assert_eq!(stream.read(&mut request).await.unwrap(), 0);
        });
        let response = handle(
            State(App::over(peer_settings(&format!("http://{address}/")))),
            Method::GET,
            "/api/stream?pane=spoke%2F%257".parse().unwrap(),
            authenticated_headers(),
            Body::empty(),
        )
        .await;
        drop(response);
        tokio::time::timeout(Duration::from_secs(1), disconnected)
            .await
            .expect("dropping downstream closes upstream")
            .unwrap();
    }

    #[tokio::test]
    async fn remote_resize_keeps_the_resize_body_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake spoke");
        let address = listener.local_addr().expect("fake spoke address");
        let mut spoke = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("hub connects");
            let mut request = Vec::new();
            loop {
                let mut part = [0; 4096];
                let read = stream.read(&mut part).await.expect("read request");
                request.extend_from_slice(&part[..read]);
                let Some(headers_end) = request.windows(4).position(|part| part == b"\r\n\r\n")
                else {
                    continue;
                };
                let length = String::from_utf8_lossy(&request[..headers_end])
                    .lines()
                    .find_map(|line| line.strip_prefix("Content-Length: "))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap();
                if request.len() >= headers_end + 4 + length {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 418 Teapot\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("answer hub");
        });
        let settings = peer_settings(&format!("http://{address}/"));
        let body = format!(
            r#"{{"pane":"spoke/%7","padding":"{}"}}"#,
            "x".repeat(super::MAX_RESIZE_BODY)
        );
        let response = handle(
            State(App::over(settings)),
            Method::POST,
            "/api/resize".parse().unwrap(),
            authenticated_headers(),
            Body::from(body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap(),
            r#"{"error":"bad json"}"#
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut spoke)
                .await
                .is_err()
        );
        spoke.abort();
    }

    #[tokio::test]
    async fn remote_reads_keep_their_get_and_head_methods() {
        let settings = peer_settings("http://127.0.0.1:0");
        for (method, path) in [
            (Method::POST, "/api/pane?id=spoke%2F%257"),
            (Method::POST, "/api/prompt?pane=spoke%2F%257"),
            (Method::POST, "/api/message?pane=spoke%2F%257&ref=0%3A0"),
            (
                Method::POST,
                "/api/files/preview?pane=spoke%2F%257&path=notes.md",
            ),
            (Method::GET, "/api/files/resolve?pane=spoke%2F%257"),
        ] {
            let response = handle(
                State(App::over(Arc::clone(&settings))),
                method,
                path.parse().unwrap(),
                authenticated_headers(),
                Body::empty(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn unreachable_remote_api_returns_an_explained_bad_gateway() {
        // Port zero cannot be a TCP destination, so no parallel test can take it.
        let settings = peer_settings("http://127.0.0.1:0");
        let response = handle(
            State(App::over(settings)),
            Method::GET,
            Uri::from_static("/api/pane?id=spoke%2F%257"),
            authenticated_headers(),
            Body::empty(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .expect("read error body");
        let body = String::from_utf8(body.to_vec()).expect("JSON is text");
        let reason = body
            .strip_prefix(r#"{"error":"peer unreachable: "#)
            .and_then(|body| body.strip_suffix(r#""}"#))
            .expect("explicit peer-unreachable error");
        assert!(!reason.is_empty(), "the gateway failure says why");
    }

    // AYEAYE-46 — the spec's "no content length", held as a fact about the
    // response rather than hoped about the wire: the body is a stream whose
    // size is unknown by construction, so no Content-Length is ever set and
    // hyper has nothing to write one from. The content type and the
    // unbuffered-proxy header are the rest of what an event stream needs to
    // arrive as events rather than as a download.
    #[tokio::test]
    async fn the_stream_response_is_an_event_stream_with_no_length() {
        let frames = crate::transcript::frames(
            ayeaye_core::session::Kind::Claude,
            "0123abcd".to_string(),
            "/nonexistent/transcript.jsonl".to_string(),
            200,
            Duration::from_millis(10),
            None,
        );
        let response = streaming(frames);
        assert_eq!(response.status(), super::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("a content type"),
            "text/event-stream"
        );
        assert_eq!(
            response
                .headers()
                .get("x-accel-buffering")
                .expect("the proxy must not buffer a stream"),
            "no"
        );
        assert!(
            response.headers().get(header::CONTENT_LENGTH).is_none(),
            "an event stream has no length; the connection is the lifetime"
        );
        // The other half of "no content length": an exact size hint is what
        // hyper would turn into one at write time. The trait lives in
        // `http_body`, which axum depends on and this crate does not name, so
        // it is borrowed for the one assertion.
        use axum::body::HttpBody as _;
        assert!(
            response.body().size_hint().exact().is_none(),
            "an exact size hint is what hyper would turn into a Content-Length"
        );
    }

    // AYEAYE-103 — the overview channel uses the same unbuffered, lengthless
    // response, and Axum's public body seam preserves its snapshot frame.
    #[tokio::test]
    async fn the_overview_event_stream_is_an_event_stream_with_no_length() {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender
            .send(
                "event: snapshot\ndata: {\"host\":\"desktop\",\"panes\":[],\"voice\":false}\n\n"
                    .to_string(),
            )
            .await
            .expect("the frame fits");
        drop(sender);
        let response = event_stream(crate::overview::test_frames(receiver));
        assert_eq!(response.status(), super::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("a content type"),
            "text/event-stream"
        );
        assert_eq!(
            response
                .headers()
                .get("x-accel-buffering")
                .expect("the proxy must not buffer a stream"),
            "no"
        );
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
        use axum::body::HttpBody as _;
        assert!(response.body().size_hint().exact().is_none());
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1_024)
                .await
                .expect("the in-memory frame is readable"),
            "event: snapshot\ndata: {\"host\":\"desktop\",\"panes\":[],\"voice\":false}\n\n"
        );
    }
}
