//! The library interface: HTTP and JSON for programs on this device, so that
//! they need neither the MPD protocol nor a copy of the library.
//! `docs/library-api.md` describes it for clients.

use crate::library::*;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{DefaultBodyLimit, Path, RawQuery, Request, State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

type Lib = State<Arc<Library>>;

/// A batch of a client's sweep, with biographies.
const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;
/// Lists are sent in pieces of about this size.
const CHUNK: usize = 32 * 1024;
/// A client that takes nothing for this long loses the list. It would hold a
/// thread and a read transaction, and with that the database's log.
const STALLED: Duration = Duration::from_secs(30);

pub async fn serve(listener: TcpListener, lib: Arc<Library>) -> std::io::Result<()> {
    // The end of a list would wait for the client's acknowledgement.
    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    axum::serve(listener, router(lib)).await
}

fn router(lib: Arc<Library>) -> Router {
    Router::new()
        .route("/library", get(status))
        .route("/library/scan", get(scan))
        .route("/library/update", post(update))
        .route("/albums", get(albums))
        .route("/albums/{id}", get(album))
        .route("/albums/{id}/cover", get(album_cover))
        .route("/artists", get(artists))
        .route("/artists/{id}", get(artist))
        .route("/tracks", get(tracks))
        .route("/tracks/{id}", get(track))
        .route("/tracks/{id}/cover", get(track_cover))
        .route("/genres", get(genres))
        .route("/enrichment", post(enrichment).layer(DefaultBodyLimit::max(MAX_BATCH_BYTES)))
        .route("/events", get(events))
        .fallback(|| async { Failure::NotFound })
        .layer(from_fn(local_only))
        .with_state(lib)
}

enum Failure {
    BadRequest(String),
    NotFound,
    Internal(Error),
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let (code, text) = match self {
            Failure::BadRequest(text) => (StatusCode::BAD_REQUEST, text),
            Failure::NotFound => (StatusCode::NOT_FOUND, "not found".into()),
            Failure::Internal(e) => {
                log::error!("library interface: {e}");
                (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
            }
        };
        (code, Json(json!({ "error": text }))).into_response()
    }
}
impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Internal(e)
    }
}

/// The listener is on the loopback address, but a browser on this device can
/// be led here by a host name that resolves to it.
async fn local_only(req: Request, next: Next) -> Response {
    if is_local(req.headers()) {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, Json(json!({ "error": "not addressed to this device" }))).into_response()
    }
}

fn is_local(headers: &header::HeaderMap) -> bool {
    let local = |host: &str| {
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        };
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    };
    let text = |name| headers.get(name).map(|h| h.to_str().unwrap_or(""));
    // A page from elsewhere can also ask for this address directly; the
    // browser then says where the page is from.
    let origin = text(header::ORIGIN).is_none_or(|o| o.split_once("://").is_some_and(|(_, host)| local(host)));
    origin && local(text(header::HOST).unwrap_or(""))
}

/// Run a query off the threads that serve the network.
async fn blocking<T: Send + 'static>(
    lib: Arc<Library>,
    f: impl FnOnce(&Library) -> Result<T> + Send + 'static,
) -> std::result::Result<T, Failure> {
    match tokio::task::spawn_blocking(move || f(&lib)).await {
        Ok(result) => Ok(result?),
        Err(e) => Err(Failure::Internal(Error::Io(std::io::Error::other(e)))),
    }
}

fn id(text: &str) -> std::result::Result<Id, Failure> {
    text.parse().map_err(|_| Failure::BadRequest(format!("not an id: {text}")))
}

/// Go through the query's parameters. `set` returns false for one it does not
/// know, which is an error: a misspelt filter would otherwise match everything.
fn parse(
    query: Option<String>,
    page: &mut Page,
    mut set: impl FnMut(&str, String) -> std::result::Result<bool, Failure>,
) -> std::result::Result<(), Failure> {
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        let number = || value.parse::<u64>().map_err(|_| Failure::BadRequest(format!("not a number: {key}={value}")));
        match key.as_ref() {
            "offset" => page.offset = number()?,
            "limit" => page.limit = Some(number()?),
            key => {
                if !set(key, value.clone().into_owned())? {
                    return Err(Failure::BadRequest(format!("unknown parameter: {key}")));
                }
            }
        }
    }
    Ok(())
}

/// Collects a list's JSON and hands it over in chunks.
struct Chunks {
    buffer: Vec<u8>,
    out: mpsc::Sender<std::io::Result<Bytes>>,
    runtime: tokio::runtime::Handle,
}

impl Chunks {
    /// False once the client is gone or has stalled.
    fn flush(&mut self) -> bool {
        let chunk = Bytes::from(std::mem::take(&mut self.buffer));
        let sent = self.runtime.block_on(tokio::time::timeout(STALLED, self.out.send(Ok(chunk))));
        matches!(sent, Ok(Ok(())))
    }
}

/// Answer with `{"version": ..., "<name>": [...]}`, written while the database
/// is read, so that a list of any length takes no memory.
///
/// The version is read before the list. If the library changes in between, the
/// client has newer content under an older version and merely asks once more.
async fn list<T: Serialize>(
    lib: Arc<Library>,
    headers: HeaderMap,
    name: &'static str,
    run: impl FnOnce(&Library, &mut dyn FnMut(T) -> bool) -> Result<()> + Send + 'static,
) -> std::result::Result<Response, Failure> {
    let version = blocking(lib.clone(), |lib| lib.version()).await?;
    let etag = format!("\"{version}\"");
    let etag_header = HeaderValue::from_str(&etag).expect("a version is ASCII");
    let known = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    if known.is_some_and(|k| k.split(',').any(|k| k.trim() == etag)) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag_header)]).into_response());
    }

    let (tx, rx) = mpsc::channel(4);
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let start = format!("{{\"version\":{},\"{name}\":[", json!(version));
        let mut chunks = Chunks { buffer: start.into_bytes(), out: tx, runtime };
        let (mut first, mut alive) = (true, true);
        let result = run(&lib, &mut |item: T| {
            if !std::mem::take(&mut first) {
                chunks.buffer.push(b',');
            }
            serde_json::to_writer(&mut chunks.buffer, &item).expect("the library's types are valid JSON");
            alive = chunks.buffer.len() < CHUNK || chunks.flush();
            alive
        });
        match result {
            Ok(()) if alive => {
                chunks.buffer.extend_from_slice(b"]}");
                chunks.flush();
            }
            Ok(()) => {}
            Err(e) => {
                // The status is sent already. Breaking off is the only way
                // left to say that the list is not complete.
                log::error!("library interface: {name}: {e}");
                let _ = chunks.out.blocking_send(Err(std::io::Error::other(e.to_string())));
            }
        }
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let json = HeaderValue::from_static("application/json");
    Ok(([(header::CONTENT_TYPE, json), (header::ETAG, etag_header)], body).into_response())
}

async fn status(State(lib): Lib) -> std::result::Result<Json<Status>, Failure> {
    blocking(lib, |lib| lib.status()).await.map(Json)
}

async fn scan(State(lib): Lib) -> Json<ScanProgress> {
    Json(lib.scan_progress())
}

async fn update(State(lib): Lib) -> StatusCode {
    lib.request_scan();
    StatusCode::ACCEPTED
}

async fn albums(State(lib): Lib, RawQuery(query): RawQuery, headers: HeaderMap) -> std::result::Result<Response, Failure> {
    let (mut q, mut page) = (AlbumQuery::default(), Page::default());
    parse(query, &mut page, |key, value| {
        match key {
            "artist" => q.artist = Some(id(&value)?),
            "artist_name" => q.artist_name = Some(value),
            "name" => q.name = Some(value),
            "genre" => q.genres.push(value),
            "text" => q.text = Some(value),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    q.page = page;
    list(lib, headers, "albums", move |lib, each| lib.each_album(&q, each)).await
}

async fn artists(State(lib): Lib, RawQuery(query): RawQuery, headers: HeaderMap) -> std::result::Result<Response, Failure> {
    let (mut q, mut page) = (ArtistQuery::default(), Page::default());
    parse(query, &mut page, |key, value| {
        match key {
            "name" => q.name = Some(value),
            "mbid" => q.mbid = Some(value),
            "genre" => q.genres.push(value),
            "text" => q.text = Some(value),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    q.page = page;
    list(lib, headers, "artists", move |lib, each| lib.each_artist(&q, each)).await
}

async fn tracks(State(lib): Lib, RawQuery(query): RawQuery, headers: HeaderMap) -> std::result::Result<Response, Failure> {
    let (mut q, mut page) = (TrackQuery::default(), Page::default());
    parse(query, &mut page, |key, value| {
        match key {
            "album" => q.album = Some(id(&value)?),
            "path" => q.path = Some(value),
            "text" => q.text = Some(value),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    q.page = page;
    list(lib, headers, "tracks", move |lib, each| lib.each_track(&q, each)).await
}

async fn genres(State(lib): Lib) -> std::result::Result<Response, Failure> {
    let genres = blocking(lib, |lib| lib.genres()).await?;
    Ok(Json(json!({ "genres": genres })).into_response())
}

/// One entry by id, or 404.
async fn one<T: Serialize + Send + 'static>(
    lib: Arc<Library>,
    text: &str,
    find: fn(&Library, Id) -> Result<Option<T>>,
) -> std::result::Result<Json<T>, Failure> {
    let id = id(text)?;
    blocking(lib, move |lib| find(lib, id)).await?.map(Json).ok_or(Failure::NotFound)
}

async fn album(State(lib): Lib, Path(id): Path<String>) -> std::result::Result<Json<AlbumDetail>, Failure> {
    one(lib, &id, Library::album).await
}
async fn artist(State(lib): Lib, Path(id): Path<String>) -> std::result::Result<Json<Artist>, Failure> {
    one(lib, &id, Library::artist).await
}
async fn track(State(lib): Lib, Path(id): Path<String>) -> std::result::Result<Json<Track>, Failure> {
    one(lib, &id, Library::track).await
}

async fn cover(lib: Arc<Library>, text: &str, find: fn(&Library, Id) -> Result<Option<Image>>) -> std::result::Result<Response, Failure> {
    let id = id(text)?;
    let image = blocking(lib, move |lib| find(lib, id)).await?.ok_or(Failure::NotFound)?;
    Ok(([(header::CONTENT_TYPE, image.mime)], image.data).into_response())
}
async fn album_cover(State(lib): Lib, Path(id): Path<String>) -> std::result::Result<Response, Failure> {
    cover(lib, &id, Library::album_cover).await
}
async fn track_cover(State(lib): Lib, Path(id): Path<String>) -> std::result::Result<Response, Failure> {
    cover(lib, &id, Library::track_cover).await
}

async fn enrichment(State(lib): Lib, Json(batch): Json<EnrichmentBatch>) -> std::result::Result<Response, Failure> {
    match blocking(lib, move |lib| Ok(lib.apply(&batch))).await? {
        Ok(applied) => Ok(Json(applied).into_response()),
        Err(ApplyError::Stale { current }) => {
            let body = json!({ "error": "the library was rebuilt", "library_generation": current });
            Ok((StatusCode::CONFLICT, Json(body)).into_response())
        }
        Err(ApplyError::Library(e)) => Err(e.into()),
    }
}

async fn events(State(lib): Lib, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| async move {
        // Ends with the client; there is nobody to report an error to.
        let _ = send_events(lib, socket).await;
    })
}

async fn send_events(lib: Arc<Library>, mut socket: WebSocket) -> Option<()> {
    let mut events = lib.subscribe();
    // Subscribed first, so nothing is lost between the state and the events.
    let mut next = Some(current(&lib).await?);
    loop {
        if let Some(event) = next.take() {
            let text = serde_json::to_string(&event).ok()?;
            socket.send(Message::Text(text.into())).await.ok()?;
        }
        tokio::select! {
            event = events.recv() => next = Some(match event {
                Ok(event) => event,
                // Too slow for every event: the state is what matters.
                Err(broadcast::error::RecvError::Lagged(_)) => current(&lib).await?,
                Err(broadcast::error::RecvError::Closed) => return None,
            }),
            // Reading answers pings and notices that the client left.
            message = socket.recv() => { message?.ok()?; }
        }
    }
}

async fn current(lib: &Arc<Library>) -> Option<Event> {
    let status = blocking(lib.clone(), |lib| lib.status()).await.ok()?;
    Some(Event::Changed { version: status.version, generation: status.generation })
}
