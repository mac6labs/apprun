//! Builds images with the BuildKit builder inside the Docker engine.
//!
//! Two connections to the Docker socket are used for each build: `/build`
//! streams progress, and `/session` is upgraded to a gRPC connection on which
//! BuildKit asks us for the build context and for secrets. The context isn't
//! sent with `/build`, because a Dockerfile with a `# syntax=` line makes
//! BuildKit read it twice, and a request body can be read only once.
use anyhow::{anyhow, bail, Context, Result};
use bytes::{Buf, Bytes, BytesMut};
use futures_util::future::poll_fn;
use http_body_util::{BodyExt, Full};
use hyper::{header, Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use prost::Message;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{net::UnixStream, sync::mpsc};

/// The parts of BuildKit's messages AppRun reads and writes.
mod proto {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Timestamp {
        #[prost(int64, tag = "1")]
        pub seconds: i64,
        #[prost(int32, tag = "2")]
        pub nanos: i32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Status {
        #[prost(message, repeated, tag = "1")]
        pub steps: Vec<Vertex>,
        #[prost(message, repeated, tag = "3")]
        pub logs: Vec<Log>,
        #[prost(message, repeated, tag = "4")]
        pub warnings: Vec<Warning>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Vertex {
        #[prost(string, tag = "1")]
        pub digest: String,
        #[prost(string, tag = "3")]
        pub name: String,
        #[prost(bool, tag = "4")]
        pub cached: bool,
        #[prost(message, optional, tag = "5")]
        pub started: Option<Timestamp>,
        #[prost(message, optional, tag = "6")]
        pub completed: Option<Timestamp>,
        #[prost(string, tag = "7")]
        pub error: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Log {
        #[prost(string, tag = "1")]
        pub vertex: String,
        #[prost(bytes = "vec", tag = "4")]
        pub message: Vec<u8>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Warning {
        #[prost(bytes = "vec", tag = "3")]
        pub short: Vec<u8>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct GetSecretRequest {
        #[prost(string, tag = "1")]
        pub id: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct GetSecretResponse {
        #[prost(bytes = "vec", tag = "1")]
        pub data: Vec<u8>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BytesMessage {
        #[prost(bytes = "bytes", tag = "1")]
        pub data: bytes::Bytes,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct HealthCheckResponse {
        #[prost(int32, tag = "1")]
        pub status: i32,
    }
}

const HEALTH: &str = "/grpc.health.v1.Health/Check";
const SECRETS: &str = "/moby.buildkit.secrets.v1.Secrets/GetSecret";
const UPLOAD: &str = "/moby.upload.v1.Upload/Pull";
/// BuildKit fetches this address through the session, whatever its path.
const CONTEXT_URL: &str = "http://buildkit-session/context.tar";
const CHUNK: usize = 256 * 1024;
const NOT_FOUND: &str = "5";
const UNIMPLEMENTED: &str = "12";

pub(crate) struct Build<'a> {
    pub socket: &'a str,
    pub context: Bytes,
    pub dockerfile: &'a str,
    pub tag: &'a str,
    /// Available to `RUN --mount=type=secret,id=NAME`. Never stored in the image.
    pub secrets: HashMap<String, String>,
}

type Sender = hyper::client::conn::http1::SendRequest<Full<Bytes>>;

async fn connect(socket: &str) -> Result<Sender> {
    let stream = UnixStream::connect(socket)
        .await
        .context("Can't connect to Docker")?;
    let (sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection.with_upgrades());
    Ok(sender)
}

/// What BuildKit may ask for during a build.
struct Shared {
    context: Bytes,
    secrets: HashMap<String, String>,
}

async fn read_json(sender: &mut Sender, method: Method, path: &str) -> Result<serde_json::Value> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "docker")
        .body(Full::new(Bytes::new()))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = response.into_body().collect().await?.to_bytes();
    if !status.is_success() {
        bail!("Docker answered {status}: {}", String::from_utf8_lossy(&body).trim());
    }
    Ok(serde_json::from_slice(&body)?)
}

/// The request that shrinks the build cache to `keep` bytes, least recently
/// used first. Docker renamed the limit in API 1.48.
fn prune_path(api: &str, keep: u64) -> String {
    let version: Vec<u32> = api.split('.').filter_map(|part| part.parse().ok()).collect();
    let limit = if version >= vec![1, 48] { "max-used-space" } else { "keep-storage" };
    format!("/v{api}/build/prune?all=true&{limit}={keep}")
}

/// Shrinks Docker's build cache to `keep` bytes and returns the bytes freed.
/// Docker skips anything a running build uses.
pub(crate) async fn prune_cache(socket: &str, keep: u64) -> Result<u64> {
    let mut sender = connect(socket).await?;
    let version = read_json(&mut sender, Method::GET, "/version").await?;
    let api = version["ApiVersion"].as_str().context("Docker didn't report its API version")?;
    let result = read_json(&mut connect(socket).await?, Method::POST, &prune_path(api, keep)).await?;
    Ok(result["SpaceReclaimed"].as_u64().unwrap_or(0))
}

/// Runs the build, sending progress lines to `lines`. Stops the build when the
/// receiver is dropped.
pub(crate) async fn run(build: Build<'_>, lines: &mpsc::Sender<String>) -> Result<()> {
    let id = format!("apprun-{}", build.tag.rsplit(':').next().unwrap_or("build"));
    let session = open_session(build.socket, &id, Arc::new(Shared { context: build.context, secrets: build.secrets })).await?;
    let result = stream_build(build.socket, &id, build.dockerfile, build.tag, lines).await;
    session.abort();
    result
}

async fn stream_build(
    socket: &str,
    session: &str,
    dockerfile: &str,
    tag: &str,
    lines: &mpsc::Sender<String>,
) -> Result<()> {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("version", "2")
        .append_pair("session", session)
        .append_pair("buildid", session)
        .append_pair("remote", CONTEXT_URL)
        .append_pair("dockerfile", dockerfile)
        .append_pair("t", tag)
        .append_pair("pull", "1")
        .append_pair("rm", "1")
        .finish();
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/build?{query}"))
        .header(header::HOST, "docker")
        .body(Full::new(Bytes::new()))?;
    let mut response = connect(socket).await?.send_request(request).await?;
    if response.status() != StatusCode::OK {
        let body = response.into_body().collect().await?.to_bytes();
        let message = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| String::from_utf8_lossy(&body).into_owned());
        bail!("Docker refused the build: {message}");
    }
    let mut buffer = BytesMut::new();
    let mut progress = Progress::default();
    loop {
        let frame = tokio::select! {
            // Dropping the connection makes Docker cancel the build.
            _ = lines.closed() => bail!("Build cancelled"),
            frame = response.frame() => frame,
        };
        let Some(frame) = frame else { break };
        if let Ok(data) = frame?.into_data() {
            buffer.extend_from_slice(&data);
        }
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let line = buffer.split_to(end + 1);
            handle_line(&line, &mut progress, lines).await?;
        }
    }
    handle_line(&buffer, &mut progress, lines).await
}

async fn handle_line(line: &[u8], progress: &mut Progress, lines: &mpsc::Sender<String>) -> Result<()> {
    if line.trim_ascii().is_empty() {
        return Ok(());
    }
    let value: serde_json::Value =
        serde_json::from_slice(line).context("Docker sent build output AppRun can't read")?;
    if let Some(error) = value["error"].as_str() {
        return Err(anyhow!("{error}"));
    }
    if value["id"] == "moby.buildkit.trace" {
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD
            .decode(value["aux"].as_str().unwrap_or_default())?;
        for text in progress.render(proto::Status::decode(data.as_slice())?) {
            let _ = lines.send(text).await;
        }
    }
    Ok(())
}

/// Turns BuildKit's progress events into the lines `docker build` prints.
#[derive(Default)]
struct Progress {
    steps: HashMap<String, Step>,
    next: usize,
}
#[derive(Default)]
struct Step {
    number: usize,
    finished: bool,
    /// Output without a line break yet.
    partial: Vec<u8>,
}
impl Progress {
    fn render(&mut self, status: proto::Status) -> Vec<String> {
        let mut out = Vec::new();
        for vertex in &status.steps {
            if vertex.started.is_some() && !self.steps.contains_key(&vertex.digest) {
                self.next += 1;
                self.steps.insert(vertex.digest.clone(), Step { number: self.next, ..Default::default() });
                out.push(format!("#{} {}", self.next, vertex.name.replace('\n', " ")));
            }
        }
        for log in status.logs {
            let Some(step) = self.steps.get_mut(&log.vertex) else { continue };
            step.partial.extend_from_slice(&log.message);
            while let Some(end) = step.partial.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = step.partial.drain(..=end).collect();
                push_output(&mut out, step.number, &line);
            }
        }
        for vertex in status.steps {
            let Some(step) = self.steps.get_mut(&vertex.digest) else { continue };
            let Some(completed) = vertex.completed.filter(|_| !step.finished) else { continue };
            step.finished = true;
            let rest = std::mem::take(&mut step.partial);
            push_output(&mut out, step.number, &rest);
            out.push(if !vertex.error.is_empty() {
                format!("#{} ERROR: {}", step.number, vertex.error)
            } else if vertex.cached {
                format!("#{} CACHED", step.number)
            } else {
                let seconds = vertex.started.map_or(0.0, |started| {
                    (completed.seconds - started.seconds) as f64
                        + f64::from(completed.nanos - started.nanos) / 1e9
                });
                format!("#{} DONE {seconds:.1}s", step.number)
            });
        }
        for warning in status.warnings {
            out.push(format!("WARNING: {}", String::from_utf8_lossy(&warning.short)));
        }
        out
    }
}
fn push_output(out: &mut Vec<String>, number: usize, line: &[u8]) {
    let text = String::from_utf8_lossy(line);
    // Progress bars rewrite one line. Keep what a terminal would show last.
    let text = text.trim_end().rsplit('\r').next().unwrap_or_default();
    if !text.is_empty() {
        out.push(format!("#{number} {text}"));
    }
}

/// Opens the connection BuildKit asks on, and answers until aborted.
async fn open_session(
    socket: &str,
    id: &str,
    shared: Arc<Shared>,
) -> Result<tokio::task::JoinHandle<()>> {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/session")
        .header(header::HOST, "docker")
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "h2c")
        .header("X-Docker-Expose-Session-Uuid", id)
        .header("X-Docker-Expose-Session-Name", "apprun")
        .header("X-Docker-Expose-Session-Grpc-Method", HEALTH)
        .header("X-Docker-Expose-Session-Grpc-Method", SECRETS)
        .header("X-Docker-Expose-Session-Grpc-Method", UPLOAD)
        .body(Full::new(Bytes::new()))?;
    let response = connect(socket).await?.send_request(request).await?;
    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        bail!("Docker can't run BuildKit builds (HTTP {}). Use Docker 23 or newer.", response.status().as_u16());
    }
    let stream = tokio::time::timeout(Duration::from_secs(10), hyper::upgrade::on(response))
        .await
        .context("Docker didn't open the build session")??;
    Ok(tokio::spawn(async move {
        let mut connection = match h2::server::handshake(TokioIo::new(stream)).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("Build session: {e}");
                return;
            }
        };
        while let Some(Ok((request, respond))) = connection.accept().await {
            let shared = shared.clone();
            tokio::spawn(async move {
                if let Err(e) = answer(request, respond, &shared).await {
                    tracing::debug!("Build session request: {e}");
                }
            });
        }
    }))
}

async fn answer(
    request: hyper::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    shared: &Shared,
) -> Result<()> {
    let path = request.uri().path().to_owned();
    if path == UPLOAD {
        // This request stays open, so answer without waiting for its end.
        let mut send = respond.send_response(grpc_head().body(())?, false)?;
        let mut context = shared.context.clone();
        while !context.is_empty() {
            let data = context.split_to(CHUNK.min(context.len()));
            send_message(&mut send, &proto::BytesMessage { data }.encode_to_vec()).await?;
        }
        return finish(send);
    }
    let mut stream = request.into_body();
    let mut body = BytesMut::new();
    while let Some(chunk) = stream.data().await {
        let chunk = chunk?;
        stream.flow_control().release_capacity(chunk.len())?;
        body.extend_from_slice(&chunk);
    }
    let reply = match path.as_str() {
        HEALTH => Ok(proto::HealthCheckResponse { status: 1 }.encode_to_vec()),
        SECRETS => {
            // gRPC puts a flag byte and a 4-byte length before the message.
            if body.len() < 5 {
                bail!("Short request");
            }
            body.advance(5);
            let id = proto::GetSecretRequest::decode(body)?.id;
            shared
                .secrets
                .get(&id)
                .map(|v| proto::GetSecretResponse { data: v.clone().into_bytes() }.encode_to_vec())
                .ok_or(NOT_FOUND)
        }
        // Includes registry sign-in: BuildKit then pulls base images anonymously.
        _ => Err(UNIMPLEMENTED),
    };
    match reply {
        Err(code) => {
            respond.send_response(grpc_head().header("grpc-status", code).body(())?, true)?;
            Ok(())
        }
        Ok(message) => {
            let mut send = respond.send_response(grpc_head().body(())?, false)?;
            send_message(&mut send, &message).await?;
            finish(send)
        }
    }
}

fn grpc_head() -> hyper::http::response::Builder {
    hyper::Response::builder().header(header::CONTENT_TYPE, "application/grpc")
}

/// Sends one gRPC message, no faster than BuildKit reads it.
async fn send_message(send: &mut h2::SendStream<Bytes>, message: &[u8]) -> Result<()> {
    let mut data = Vec::with_capacity(message.len() + 5);
    data.push(0u8);
    data.extend_from_slice(&(message.len() as u32).to_be_bytes());
    data.extend_from_slice(message);
    let mut data = Bytes::from(data);
    while !data.is_empty() {
        send.reserve_capacity(data.len());
        let ready = poll_fn(|cx| send.poll_capacity(cx))
            .await
            .ok_or_else(|| anyhow!("Session closed"))??;
        send.send_data(data.split_to(ready.min(data.len())), false)?;
    }
    Ok(())
}
fn finish(mut send: h2::SendStream<Bytes>) -> Result<()> {
    let mut trailers = hyper::HeaderMap::new();
    trailers.insert("grpc-status", header::HeaderValue::from_static("0"));
    send.send_trailers(trailers)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(digest: &str, done: bool, error: &str) -> proto::Vertex {
        proto::Vertex {
            digest: digest.into(),
            name: format!("RUN {digest}"),
            cached: false,
            started: Some(proto::Timestamp { seconds: 10, nanos: 0 }),
            completed: done.then_some(proto::Timestamp { seconds: 11, nanos: 500_000_000 }),
            error: error.into(),
        }
    }
    fn log(vertex: &str, message: &str) -> proto::Log {
        proto::Log { vertex: vertex.into(), message: message.into() }
    }

    #[test]
    fn cache_limit_uses_the_name_docker_knows() {
        assert_eq!(prune_path("1.43", 5), "/v1.43/build/prune?all=true&keep-storage=5");
        assert_eq!(prune_path("1.48", 5), "/v1.48/build/prune?all=true&max-used-space=5");
        assert_eq!(prune_path("1.100", 5), "/v1.100/build/prune?all=true&max-used-space=5");
    }

    #[test]
    fn prints_each_step_once_and_joins_split_lines() {
        let mut progress = Progress::default();
        let first = progress.render(proto::Status {
            steps: vec![step("a", false, "")],
            logs: vec![log("a", "one\ntw"), log("unknown", "x\n")],
            warnings: vec![],
        });
        assert_eq!(first, ["#1 RUN a", "#1 one"]);
        let second = progress.render(proto::Status {
            steps: vec![step("a", true, ""), step("b", true, "exit code: 1")],
            logs: vec![log("a", "o\n10%\r90%\nlast")],
            warnings: vec![],
        });
        assert_eq!(
            second,
            ["#2 RUN b", "#1 two", "#1 90%", "#1 last", "#1 DONE 1.5s", "#2 ERROR: exit code: 1"]
        );
        let again = progress.render(proto::Status { steps: vec![step("a", true, "")], ..Default::default() });
        assert!(again.is_empty());
    }
}
