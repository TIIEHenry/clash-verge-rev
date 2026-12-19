use super::super::{
    models::{PROFILE_KIND, encode_against, parse_profile},
    transport::{DavFailure, WebdavClient},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    task::JoinHandle,
};

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
}
#[derive(Default)]
struct ServerState {
    requests: Vec<Recorded>,
    objects: HashMap<String, (Vec<u8>, String)>,
    revision: u64,
    inject_conflict: bool,
    ignore_conditions: bool,
}
struct Server {
    url: String,
    state: Arc<Mutex<ServerState>>,
    task: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server() -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(ServerState::default()));
    let shared = Arc::clone(&state);
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let state = Arc::clone(&shared);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0; 8192];
                let (header_end, content_len) = loop {
                    let read = stream.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buffer[..index]);
                        let len = headers
                            .lines()
                            .find_map(|line| {
                                line.split_once(':')
                                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        break (index + 4, len);
                    }
                };
                while buffer.len() < header_end + content_len {
                    let read = stream.read(&mut chunk).await.unwrap();
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let head = String::from_utf8_lossy(&buffer[..header_end]);
                let mut lines = head.lines();
                let mut start = lines.next().unwrap().split_whitespace();
                let method = start.next().unwrap().to_owned();
                let path = start.next().unwrap().to_owned();
                let headers: HashMap<_, _> = lines
                    .filter_map(|line| {
                        line.split_once(':')
                            .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned()))
                    })
                    .collect();
                let body = &buffer[header_end..header_end + content_len];
                let (status, extra, response_body) = respond(&state, Recorded { method, path, headers }, body);
                let response = format!(
                    "HTTP/1.1 {status} response\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
                    response_body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.write_all(&response_body).await.unwrap();
            });
        }
    });
    Server { url, state, task }
}

fn respond(shared: &Mutex<ServerState>, request: Recorded, body: &[u8]) -> (u16, String, Vec<u8>) {
    let mut state = shared.lock().unwrap();
    state.requests.push(request.clone());
    let Recorded { method, path, headers } = request;
    if path.ends_with("locked.json") {
        return (423, String::new(), vec![]);
    }
    if path.ends_with("rate.json") {
        return (429, "Retry-After: 7\r\n".into(), vec![]);
    }
    if path.ends_with("redirect.json") {
        return (302, "Location: http://127.0.0.1:1/leak\r\n".into(), vec![]);
    }
    if method == "PROPFIND" {
        return (207, "Content-Type: application/xml\r\n".into(), format!(r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>{path}</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response></D:multistatus>"#).into_bytes());
    }
    if method == "GET" {
        return state
            .objects
            .get(&path)
            .map_or((404, String::new(), vec![]), |(body, etag)| {
                (200, format!("ETag: {etag}\r\n"), body.clone())
            });
    }
    if !state.ignore_conditions {
        let existing = state.objects.get(&path);
        if headers.get("if-none-match").is_some_and(|value| value == "*") && existing.is_some() {
            return (412, String::new(), vec![]);
        }
        if headers
            .get("if-match")
            .is_some_and(|value| existing.is_none_or(|(_, etag)| etag != value))
        {
            return (412, String::new(), vec![]);
        }
    }
    if method == "PUT" {
        if state.inject_conflict && path.ends_with("profiles/a.json") {
            state.inject_conflict = false;
            let mut raw: Value = serde_json::from_slice(&state.objects[&path].0).unwrap();
            raw["future"] = json!({"epoch":2});
            state.revision += 1;
            let etag = format!("\"r{}\"", state.revision);
            state.objects.insert(path, (serde_json::to_vec(&raw).unwrap(), etag));
            return (412, String::new(), vec![]);
        }
        state.revision += 1;
        let etag = format!("\"r{}\"", state.revision);
        state.objects.insert(path, (body.to_vec(), etag.clone()));
        return (201, format!("ETag: {etag}\r\n"), vec![]);
    }
    let status = if method == "DELETE" {
        state.objects.remove(&path);
        204
    } else {
        405
    };
    drop(state);
    (status, String::new(), vec![])
}

fn client(server: &Server) -> WebdavClient {
    WebdavClient::new(&server.url, "sync", "user".into(), "password".into(), true).unwrap()
}

#[tokio::test]
async fn read_snapshot_only_issues_get_and_propfind() {
    let server = server().await;
    let client = client(&server);
    let snapshot = client.read_snapshot().await.unwrap();
    assert!(snapshot.entries.is_empty() && snapshot.meta.is_none());
    let state = server.state.lock().unwrap();
    assert_eq!(state.requests.len(), 3);
    assert!(
        state
            .requests
            .iter()
            .all(|request| matches!(request.method.as_str(), "GET" | "PROPFIND"))
    );
    assert!(
        state
            .requests
            .iter()
            .all(|request| request.headers.contains_key("authorization"))
    );
    drop(state);
}

#[tokio::test]
async fn real_http_cas_reloads_unknown_fields_after_412_without_unconditional_write() {
    let server = server().await;
    let initial =
        json!({"kind":PROFILE_KIND, "version":1, "uuid":"a", "name":"original", "type":"File", "future":{"epoch":1}});
    {
        let mut state = server.state.lock().unwrap();
        state.revision = 10;
        state.objects.insert(
            "/sync/profiles/a.json".into(),
            (serde_json::to_vec(&initial).unwrap(), "\"initial\"".into()),
        );
        state.inject_conflict = true;
    }
    let client = client(&server);
    let writer = client.verify_conditions("_cas-client-1.json").await.unwrap();
    let mut merges = 0;
    let published = writer
        .update("profiles/a.json", false, |latest| {
            merges += 1;
            let latest = latest.unwrap();
            let mut wire = parse_profile(&latest.body)?;
            wire.value.name = "edited".into();
            encode_against(&wire.value, &wire.raw)
        })
        .await
        .unwrap();
    let final_raw: Value = serde_json::from_slice(&published.body).unwrap();
    assert_eq!(merges, 2);
    assert_eq!(final_raw["future"]["epoch"], 2);
    assert_eq!(final_raw["name"], "edited");
    assert!(
        writer
            .update("profiles/missing.json", false, |_| Ok(vec![]))
            .await
            .is_err()
    );
    let state = server.state.lock().unwrap();
    assert!(
        state
            .requests
            .iter()
            .filter(|request| matches!(request.method.as_str(), "PUT" | "DELETE"))
            .all(|request| request.headers.contains_key("if-match")
                || request.headers.get("if-none-match").is_some_and(|value| value == "*"))
    );
    assert!(
        !state
            .requests
            .iter()
            .any(|request| matches!(request.method.as_str(), "MOVE" | "UNLOCK"))
    );
    assert!(!state.objects.keys().any(|path| path.contains("_cas-")));
    drop(state);
}

#[tokio::test]
async fn unreliable_endpoint_does_not_acquire_writer_and_errors_keep_lock_retry_metadata() {
    let server = server().await;
    let client = client(&server);
    server.state.lock().unwrap().ignore_conditions = true;
    assert!(client.verify_conditions("_cas-client-2.json").await.is_err());
    let lock = client.get("locked.json").await.unwrap_err();
    assert_eq!(lock.downcast_ref::<DavFailure>().unwrap().code, "locked");
    assert_eq!(
        client
            .get("redirect.json")
            .await
            .unwrap_err()
            .downcast_ref::<DavFailure>()
            .unwrap()
            .code,
        "redirect"
    );
    let rate = client.get("rate.json").await.unwrap_err();
    assert_eq!(
        rate.downcast_ref::<DavFailure>().unwrap().retry_after.as_deref(),
        Some("7")
    );
    let requests_before = server.state.lock().unwrap().requests.len();
    assert_eq!(
        client
            .get("another.json")
            .await
            .unwrap_err()
            .downcast_ref::<DavFailure>()
            .unwrap()
            .status,
        Some(429)
    );
    assert_eq!(requests_before, server.state.lock().unwrap().requests.len());
    assert!(
        !server
            .state
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|request| request.method == "UNLOCK")
    );
}
