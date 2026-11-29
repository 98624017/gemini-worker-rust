use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, post},
};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, task::JoinHandle};

const MIB: usize = 1024 * 1024;
const PART_SIZE: usize = 5 * MIB;
const WIRE_CHUNK: usize = 96 * 1024 + 1;

#[derive(Debug, Copy, Clone)]
pub struct Link {
    pub down_mib: u32,
    pub up_mib: u32,
    pub rtt_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Observation {
    pub upstream_requests: usize,
    pub source_start: Option<Instant>,
    pub source_last: Option<Instant>,
    pub first_data: Option<Instant>,
    pub object_ready: Option<Instant>,
    pub committed: bool,
    pub creates: usize,
    pub parts: Vec<usize>,
    pub peak_active_parts: usize,
    pub puts: usize,
    pub completes: usize,
    pub aborts: usize,
}

#[derive(Default)]
struct Run {
    obs: Observation,
    upload_key: Option<String>,
    tags: BTreeMap<usize, String>,
    fail_part: Option<usize>,
    active_parts: usize,
    short_body: bool,
}

struct Inner {
    link: Link,
    wire: Bytes,
    expected: Bytes,
    run: Mutex<Run>,
    upload_lane: tokio::sync::Mutex<()>,
}

pub struct Lab {
    pub base: String,
    inner: Arc<Inner>,
    server: JoinHandle<()>,
}

impl Lab {
    pub async fn new(link: Link, wire: Bytes, expected: Bytes) -> Result<Self> {
        let inner = Arc::new(Inner {
            link,
            wire,
            expected,
            run: Mutex::default(),
            upload_lane: tokio::sync::Mutex::new(()),
        });
        let app = Router::new()
            .route("/v1beta/models/demo:generateContent", post(source))
            .route("/v1/images/generations", post(source))
            .route("/bucket/{*key}", any(sink))
            .with_state(inner.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self {
            base,
            inner,
            server,
        })
    }

    pub fn reset(&self) {
        *self.inner.run.lock().unwrap() = Run::default();
    }

    pub fn observation(&self) -> Observation {
        self.inner.run.lock().unwrap().obs.clone()
    }

    pub fn fail_part(&self, number: usize) {
        self.inner.run.lock().unwrap().fail_part = Some(number);
    }

    pub fn truncate_http_body(&self) {
        self.inner.run.lock().unwrap().short_body = true;
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.server.abort();
    }
}

// 按累计字节设置时钟，避免每个小块的调度延迟被算成额外的带宽限制。
async fn pace(start: Instant, bytes: usize, mib_per_second: u32) {
    if mib_per_second > 0 {
        let seconds = bytes as f64 / (f64::from(mib_per_second) * MIB as f64);
        let deadline = start + Duration::from_secs_f64(seconds);
        if deadline > Instant::now() {
            tokio::time::sleep_until(deadline.into()).await;
        }
    }
}

async fn source(State(inner): State<Arc<Inner>>) -> Response {
    let start = Instant::now();
    let short_body = {
        let mut run = inner.run.lock().unwrap();
        run.obs.upstream_requests += 1;
        run.obs.source_start = Some(start);
        run.short_body
    };
    let length = inner.wire.len();
    let chunks = stream::unfold((inner, 0), move |(inner, offset)| async move {
        if offset == length {
            return None;
        }
        let end = (offset + WIRE_CHUNK).min(length);
        pace(start, end, inner.link.down_mib).await;
        let chunk = inner.wire.slice(offset..end);
        if end == length {
            inner.run.lock().unwrap().obs.source_last = Some(Instant::now());
        }
        Some((Ok::<_, Infallible>(chunk), (inner, end)))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, length + usize::from(short_body))
        .body(Body::from_stream(chunks))
        .unwrap()
}

async fn sink(State(inner): State<Arc<Inner>>, req: Request) -> Response {
    let is_part = req.method() == Method::PUT && req.uri().query().is_some();
    if is_part {
        let mut run = inner.run.lock().unwrap();
        run.active_parts += 1;
        run.obs.peak_active_parts = run.obs.peak_active_parts.max(run.active_parts);
    }
    let rtt = Duration::from_millis(inner.link.rtt_ms);
    if !rtt.is_zero() {
        tokio::time::sleep(rtt / 2).await;
    }
    let result = handle_sink(&inner, req).await;
    if !rtt.is_zero() {
        tokio::time::sleep(rtt - rtt / 2).await;
    }
    if is_part {
        inner.run.lock().unwrap().active_parts -= 1;
    }
    match result {
        Ok((response, commit)) => {
            if commit {
                let mut run = inner.run.lock().unwrap();
                run.obs.committed = true;
                run.obs.object_ready = Some(Instant::now());
            }
            response
        }
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}

async fn handle_sink(inner: &Inner, req: Request) -> Result<(Response, bool)> {
    let key = req.uri().path().to_owned();
    let query: HashMap<_, _> =
        url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    if query.is_empty() && req.method() == Method::PUT {
        inner.run.lock().unwrap().obs.puts += 1;
        accept_bytes(inner, req, &inner.expected).await?;
        ensure!(
            inner.run.lock().unwrap().obs.source_last.is_some(),
            "PUT before source EOF"
        );
        return Ok((StatusCode::OK.into_response(), true));
    }
    if query.contains_key("uploads") && req.method() == Method::POST {
        let mut run = inner.run.lock().unwrap();
        ensure!(run.upload_key.is_none(), "multipart upload already exists");
        run.upload_key = Some(key);
        run.obs.creates += 1;
        return Ok(("<InitiateMultipartUploadResult><UploadId>bench</UploadId></InitiateMultipartUploadResult>".into_response(), false));
    }
    ensure!(
        query.get("uploadId").map(String::as_str) == Some("bench")
            && inner.run.lock().unwrap().upload_key.as_deref() == Some(key.as_str()),
        "unknown multipart upload"
    );
    match *req.method() {
        Method::PUT => {
            let number: usize = query
                .get("partNumber")
                .context("missing partNumber")?
                .parse()?;
            ensure!(
                (1..=inner.expected.len().div_ceil(PART_SIZE)).contains(&number),
                "unexpected part number: {number}"
            );
            let start = (number - 1) * PART_SIZE;
            let end = (start + PART_SIZE).min(inner.expected.len());
            let digest = accept_bytes(inner, req, &inner.expected[start..end]).await?;
            let mut run = inner.run.lock().unwrap();
            ensure!(run.fail_part != Some(number), "injected UploadPart failure");
            let tag = format!("\"{number}-{digest}\"");
            let mut response = StatusCode::OK.into_response();
            response
                .headers_mut()
                .insert(header::ETAG, HeaderValue::from_str(&tag)?);
            run.tags.insert(number, tag);
            run.obs.parts.push(end - start);
            Ok((response, false))
        }
        Method::POST => {
            let body = to_bytes(req.into_body(), MIB).await?;
            let mut run = inner.run.lock().unwrap();
            run.obs.completes += 1;
            ensure!(run.obs.source_last.is_some(), "Complete before source EOF");
            ensure!(
                run.tags.len() == inner.expected.len().div_ceil(PART_SIZE),
                "missing part"
            );
            check_completion(std::str::from_utf8(&body)?, &run.tags)?;
            run.upload_key = None;
            Ok(("<CompleteMultipartUploadResult><ETag>\"bench\"</ETag></CompleteMultipartUploadResult>".into_response(), true))
        }
        Method::DELETE => {
            let mut run = inner.run.lock().unwrap();
            ensure!(
                run.active_parts == 0,
                "Abort while parts are still in flight"
            );
            run.obs.aborts += 1;
            run.upload_key = None;
            run.tags.clear();
            Ok((StatusCode::NO_CONTENT.into_response(), false))
        }
        _ => bail!("unexpected S3 operation"),
    }
}

async fn accept_bytes(inner: &Inner, req: Request, expected: &[u8]) -> Result<String> {
    let _lane = inner.upload_lane.lock().await;
    let headers = req.headers();
    let length: usize = headers
        .get(header::CONTENT_LENGTH)
        .context("missing Content-Length")?
        .to_str()?
        .parse()?;
    ensure!(
        length == expected.len(),
        "Content-Length {length}, expected {}",
        expected.len()
    );
    let signed_hash = headers
        .get("x-amz-content-sha256")
        .context("missing payload hash")?
        .to_str()?
        .to_owned();
    let mut chunks = req.into_body().into_data_stream();
    let mut offset = 0;
    let mut hasher = Sha256::new();
    let start = Instant::now();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if !chunk.is_empty() && offset == 0 {
            inner
                .run
                .lock()
                .unwrap()
                .obs
                .first_data
                .get_or_insert_with(Instant::now);
        }
        let end = offset + chunk.len();
        ensure!(
            expected.get(offset..end) == Some(chunk.as_ref()),
            "wrong image bytes at offset {offset}"
        );
        hasher.update(&chunk);
        offset = end;
        pace(start, offset, inner.link.up_mib).await;
    }
    ensure!(offset == length, "received {offset} of {length} bytes");
    let digest = hex::encode(hasher.finalize());
    ensure!(signed_hash == digest, "payload SHA-256 mismatch");
    Ok(digest)
}

fn check_completion(xml: &str, tags: &BTreeMap<usize, String>) -> Result<()> {
    let (_, root) = xml
        .split_once("<CompleteMultipartUpload")
        .context("missing XML root")?;
    let (_, body) = root.split_once('>').context("incomplete XML root")?;
    let mut body = body
        .trim()
        .strip_suffix("</CompleteMultipartUpload>")
        .context("missing closing root")?
        .trim();
    for (number, tag) in tags {
        let part = body
            .strip_prefix("<Part>")
            .context("missing ordered part")?;
        let (part, rest) = part.split_once("</Part>").context("unclosed part")?;
        let text = |name: &str| {
            let (_, after) = part.split_once(&format!("<{name}>"))?;
            Some(after.split_once(&format!("</{name}>"))?.0.trim())
        };
        ensure!(
            text("PartNumber")
                .context("missing PartNumber")?
                .parse::<usize>()?
                == *number,
            "wrong part order"
        );
        ensure!(
            text("ETag")
                .context("missing ETag")?
                .replace("&quot;", "\"")
                == *tag,
            "wrong ETag at part {number}"
        );
        body = rest.trim();
    }
    ensure!(body.is_empty(), "unexpected extra parts");
    Ok(())
}
