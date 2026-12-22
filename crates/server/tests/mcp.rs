//! End-to-end and security tests for attenuated per-run Biscuit tokens and the local
//! authenticated MCP JSON-RPC endpoint (`POST /v1/mcp`).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use nc_claude::testkit::fake::{Fake, Step};
use nc_claude::{SpawnConfig, Transport};
use nc_protocol::wire::{UPGRADE_METHOD, WS_PATH, header};
use nc_server::listener::{self, Server};
use nc_server::mcp::{MCP_METHOD, MCP_PATH, THREAD_HEADER};
use nc_server::tailnet::{BoxFuture, Identify};
use nc_server::{Config, Engine, Launcher};
use nc_trust::{Authority, FileKey, Peer, Restriction, Signer, Verifier, attenuate, unix_now};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const OWNER: &str = "me@example.com";

struct FakeLauncher(Fake);
impl Launcher for FakeLauncher {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        Ok(self.0.launch(&cfg.start))
    }
}

struct StaticPeer(Mutex<Peer>);
impl Identify for StaticPeer {
    fn whois(&self, _: SocketAddr) -> BoxFuture<'_, Result<Peer, nc_server::tailnet::Error>> {
        let p = self.0.lock().unwrap().clone();
        Box::pin(async move { Ok(p) })
    }
}

struct World {
    addr: SocketAddr,
    server: Arc<Server>,
    fake: Fake,
    dir: std::path::PathBuf,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn world(name: &str) -> World {
    let dir = std::env::temp_dir().join(format!("nc-mcp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = Fake::default();
    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open(cfg, Arc::new(FakeLauncher(fake.clone()))).unwrap();
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let peer = Arc::new(StaticPeer(Mutex::new(Peer {
        node: "mac.example.ts.net.".into(),
        user: Some(OWNER.into()),
        tags: vec![],
    })));
    let identify: Arc<dyn Identify> = peer;
    let server = Arc::new(Server::new(
        engine,
        authority,
        verifier,
        OWNER.into(),
        identify,
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(listener::serve(
        socket,
        server.clone(),
        std::future::pending(),
    ));
    World {
        addr,
        server,
        fake,
        dir,
    }
}

#[allow(clippy::too_many_arguments)]
async fn post_mcp_raw(
    addr: SocketAddr,
    key: &FileKey,
    token: &str,
    thread_header: Option<&str>,
    body: &[u8],
    sign_body: Option<&[u8]>,
    ts: u64,
    nonce_override: Option<[u8; 16]>,
) -> (StatusCode, String) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let signed_payload = sign_body.unwrap_or(body);
    let proof = match nonce_override {
        Some(nonce) => {
            let binding = nc_trust::binding(Some(token)).unwrap();
            let input =
                nc_trust::signing_input(MCP_METHOD, MCP_PATH, signed_payload, ts, &nonce, &binding);
            nc_trust::Proof {
                key: key.public_key(),
                ts,
                nonce,
                sig: key.sign(&input),
            }
        }
        None => {
            nc_trust::prove(key, Some(token), MCP_METHOD, MCP_PATH, signed_payload, ts).unwrap()
        }
    };

    let mut builder = Request::builder()
        .method(MCP_METHOD)
        .uri(MCP_PATH)
        .header("host", addr.to_string())
        .header("content-type", "application/json")
        .header(header::TOKEN, token)
        .header(header::KEY, hex::encode(&proof.key))
        .header(header::TS, proof.ts.to_string())
        .header(header::NONCE, hex::encode(proof.nonce))
        .header(header::SIG, B64.encode(&proof.sig));
    if let Some(tid) = thread_header {
        builder = builder.header(THREAD_HEADER, tid);
    }
    let req = builder
        .body(Full::new(Bytes::copy_from_slice(body)))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn post_mcp(
    addr: SocketAddr,
    key: &FileKey,
    token: &str,
    thread_id: &str,
    payload: Value,
) -> (StatusCode, Value) {
    let body = serde_json::to_vec(&payload).unwrap();
    let (status, text) = post_mcp_raw(
        addr,
        key,
        token,
        Some(thread_id),
        &body,
        None,
        unix_now(),
        None,
    )
    .await;
    let val = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    (status, val)
}

#[tokio::test]
async fn mcp_end_to_end_tools_domain_isolation_and_secret_privacy() {
    let w = world("e2e").await;
    let proj_acme = w.dir.join("acme-repo");
    let proj_oss = w.dir.join("oss-repo");
    std::fs::create_dir_all(&proj_acme).unwrap();
    std::fs::create_dir_all(&proj_oss).unwrap();

    let dom_acme = w
        .server
        .engine
        .set_domain(
            None,
            "acme",
            &[proj_acme.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let dom_oss = w
        .server
        .engine
        .set_domain(None, "oss", &[proj_oss.to_string_lossy().into_owned()], &[])
        .unwrap();
    let acc_acme = w
        .server
        .engine
        .add_account_for("claude", "acme", None, Some(&dom_acme))
        .unwrap();
    let acc_oss = w
        .server
        .engine
        .add_account_for("claude", "oss", None, Some(&dom_oss))
        .unwrap();
    let pid_acme = w
        .server
        .engine
        .add_project(&proj_acme, "acme-repo")
        .unwrap();
    let pid_oss = w.server.engine.add_project(&proj_oss, "oss-repo").unwrap();

    // Parent thread runs in `plan` mode inside `acme`.
    let t_acme = w
        .server
        .engine
        .create_thread_with_mode(
            &pid_acme,
            &acc_acme,
            "Investigate alpha roadmap",
            "haiku",
            &[],
            None,
            Some("plan"),
        )
        .unwrap();
    let t_acme_2 = w
        .server
        .engine
        .create_thread(&pid_acme, &acc_acme, "Alpha billing notes", "haiku")
        .unwrap();
    let t_oss = w
        .server
        .engine
        .create_thread(&pid_oss, &acc_oss, "Alpha OSS secret plans", "haiku")
        .unwrap();

    let grant = w
        .server
        .mint_agent_run(&t_acme, Duration::from_secs(60))
        .unwrap();

    // 1. initialize + tools/list
    let (st, init) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(init["result"]["serverInfo"]["name"], "nix3code");

    let (st, list) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"thread_search"));
    assert!(names.contains(&"thread_read"));
    assert!(names.contains(&"thread_set_title"));
    assert!(names.contains(&"delegate_task"));
    assert!(names.contains(&"request_secret"));

    // 2. thread_set_title updates caller's own thread title
    let (st, res) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "thread_set_title",
                "arguments": { "title": "Alpha Architecture Plan" }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["result"]["isError"], false);
    assert_eq!(
        w.server
            .engine
            .thread(&t_acme)
            .unwrap()
            .unwrap()
            .thread
            .title,
        "Alpha Architecture Plan"
    );

    // 3. thread_search is strictly domain-isolated: finds acme threads, NEVER oss threads
    let (st, search) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "thread_search",
                "arguments": { "query": "Alpha", "limit": 10 }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let found_ids: Vec<&str> = search["result"]["structuredContent"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["thread_id"].as_str().unwrap())
        .collect();
    assert!(found_ids.contains(&t_acme.as_str()));
    assert!(found_ids.contains(&t_acme_2.as_str()));
    assert!(
        !found_ids.contains(&t_oss.as_str()),
        "cross-domain thread leaked into search: {found_ids:?}"
    );

    // 4. thread_read: same-domain allowed, cross-domain refused
    let (st, ok_read) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "thread_read",
                "arguments": { "thread_id": t_acme_2 }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ok_read["result"]["isError"], false);
    assert_eq!(
        ok_read["result"]["structuredContent"]["thread"]["id"],
        t_acme_2
    );

    let (st, bad_read) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "thread_read",
                "arguments": { "thread_id": t_oss }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bad_read["result"]["isError"], true);
    assert!(
        bad_read["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("another authorization domain")
    );

    // 5. delegate_task: parent in `plan` mode CANNOT escalate child to `acceptEdits`, CAN delegate in `plan`
    let (st, esc) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": {
                    "task": "edit files",
                    "permission_mode": "acceptEdits"
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(esc["result"]["isError"], true);
    assert!(
        esc["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("cannot exceed parent mode")
    );

    w.fake.script(vec![Step::Text("Child plan ready".into())]);
    let (st, delegated) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t_acme,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": {
                    "task": "Draft architecture checklist",
                    "title": "Child Checklist"
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(delegated["result"]["isError"], false);
    let child_id = delegated["result"]["structuredContent"]["thread_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = w.server.engine.thread(&child_id).unwrap().unwrap();
    assert_eq!(child.thread.permission_mode, "plan");
    assert_eq!(child.thread.project_id, pid_acme);
    assert_eq!(child.thread.title, "Child Checklist");

    // 6. request_secret: pauses until user responds in memory; secret NEVER touches SQLite
    w.fake.script(vec![Step::Hang("waiting".into())]);
    w.server.engine.send(&t_acme, "need secret").await.unwrap();

    let addr = w.addr;
    let secret_key = FileKey::from_bytes(&grant.key.to_bytes()).unwrap();
    let secret_tok = grant.token.clone();
    let secret_tid = t_acme.clone();
    let mcp_call = tokio::spawn(async move {
        post_mcp(
            addr,
            &secret_key,
            &secret_tok,
            &secret_tid,
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "request_secret",
                    "arguments": {
                        "name": "DEPLOY_TOKEN",
                        "prompt": "Enter deploy token for staging"
                    }
                }
            }),
        )
        .await
    });

    // Wait for the pending RequestSecret card to open in the thread.
    let deadline = Instant::now() + Duration::from_secs(5);
    let req_id = loop {
        let d = w.server.engine.thread(&t_acme).unwrap().unwrap();
        if let Some(r) = d.requests.iter().find(|r| {
            r.tool_name == "RequestSecret" && r.status == nc_protocol::RequestStatus::Pending
        }) {
            break r.id.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for RequestSecret"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    const SECRET_VAL: &str = "s3cr3t-super-sensitive-value-991";
    w.server
        .engine
        .respond_with(
            &t_acme,
            &req_id,
            true,
            Some(json!({ "secret": SECRET_VAL })),
            None,
            false,
        )
        .await
        .unwrap();

    let (st, secret_resp) = mcp_call.await.unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(secret_resp["result"]["isError"], false);
    assert_eq!(
        secret_resp["result"]["structuredContent"]["secret"],
        SECRET_VAL
    );

    // Audit: the secret value must NEVER appear anywhere in the SQLite event log or projections.
    let all_events = w.server.engine.events_after(0, None, 1000).unwrap();
    let dump = serde_json::to_string(&all_events).unwrap();
    assert!(
        !dump.contains(SECRET_VAL),
        "secret leaked into SQLite event log!"
    );
    let detail_dump = serde_json::to_string(&w.server.engine.thread(&t_acme).unwrap()).unwrap();
    assert!(
        !detail_dump.contains(SECRET_VAL),
        "secret leaked into thread projection!"
    );

    w.server.engine.shutdown().await;
}

#[tokio::test]
async fn attenuated_agent_token_cannot_widen_escape_replay_or_survive_revocation() {
    let w = world("security").await;
    let proj = w.dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = w.server.engine.add_project(&proj, "repo").unwrap();
    let acc = w
        .server
        .engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let t1 = w
        .server
        .engine
        .create_thread(&pid, &acc, "Thread 1", "haiku")
        .unwrap();
    let t2 = w
        .server
        .engine
        .create_thread(&pid, &acc, "Thread 2", "haiku")
        .unwrap();

    let grant = w
        .server
        .mint_agent_run(&t1, Duration::from_secs(60))
        .unwrap();

    // 1. Agent token CANNOT connect to /v1/ws (lacks `connect` right).
    let mut ws_req = format!("ws://{}{WS_PATH}", w.addr)
        .into_client_request()
        .unwrap();
    let p = nc_trust::prove(
        &grant.key,
        Some(&grant.token),
        UPGRADE_METHOD,
        WS_PATH,
        b"",
        unix_now(),
    )
    .unwrap();
    ws_req
        .headers_mut()
        .insert(header::KEY, hex::encode(&p.key).parse().unwrap());
    ws_req
        .headers_mut()
        .insert(header::TS, p.ts.to_string().parse().unwrap());
    ws_req
        .headers_mut()
        .insert(header::NONCE, hex::encode(p.nonce).parse().unwrap());
    ws_req
        .headers_mut()
        .insert(header::SIG, B64.encode(&p.sig).parse().unwrap());
    ws_req
        .headers_mut()
        .insert(header::TOKEN, grant.token.parse().unwrap());
    let ws_err = tokio_tungstenite::connect_async(ws_req).await.unwrap_err();
    assert!(
        matches!(ws_err, tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status() == StatusCode::UNAUTHORIZED),
        "agent token should be denied on /v1/ws, got {ws_err:?}"
    );

    // 2. Agent token CANNOT act on thread t2 or without x-nc-thread.
    let (st, _) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t2,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "thread_set_title", "arguments": { "title": "Hijacked" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    }))
    .unwrap();
    let (st, _) = post_mcp_raw(
        w.addr,
        &grant.key,
        &grant.token,
        None,
        &body,
        None,
        unix_now(),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Widening via raw Datalog block cannot grant thread(t2) or extra rights.
    let widened = attenuate(
        &grant.token,
        w.server.authority.public(),
        &[Restriction::Raw(format!(
            "thread(\"{t2}\"); right(\"*\"); right(\"connect\");"
        ))],
    )
    .unwrap();
    let (st, _) = post_mcp(
        w.addr,
        &grant.key,
        &widened,
        &t2,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 4. Tampered body fails signature verification.
    let real_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/list",
        "params": {}
    }))
    .unwrap();
    let tampered_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": { "name": "thread_set_title", "arguments": { "title": "Tampered" } }
    }))
    .unwrap();
    let (st, _) = post_mcp_raw(
        w.addr,
        &grant.key,
        &grant.token,
        Some(&t1),
        &tampered_body,
        Some(&real_body),
        unix_now(),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 5. Exact replay of a valid signed MCP request fails.
    let fixed_nonce = [0x42u8; 16];
    let ts = unix_now();
    let (st1, _) = post_mcp_raw(
        w.addr,
        &grant.key,
        &grant.token,
        Some(&t1),
        &real_body,
        None,
        ts,
        Some(fixed_nonce),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    let (st2, msg2) = post_mcp_raw(
        w.addr,
        &grant.key,
        &grant.token,
        Some(&t1),
        &real_body,
        None,
        ts,
        Some(fixed_nonce),
    )
    .await;
    assert_eq!(st2, StatusCode::UNAUTHORIZED);
    assert!(msg2.contains("replayed"), "got: {msg2}");

    // 6. Revoking the run immediately invalidates the token.
    w.server.revoke_agent_run(&grant.revocation_id);
    let (st, msg) = post_mcp(
        w.addr,
        &grant.key,
        &grant.token,
        &t1,
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(msg["raw"].as_str().unwrap_or("").contains("revoked"));

    // 7. An already-expired token is refused.
    let exp_key = FileKey::generate();
    let expired_tok = w
        .server
        .authority
        .issue_agent_run(
            OWNER,
            &exp_key.public_key(),
            &t1,
            SystemTime::now() - Duration::from_secs(10),
        )
        .unwrap();
    let (st, _) = post_mcp(
        w.addr,
        &exp_key,
        &expired_tok,
        &t1,
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    w.server.engine.shutdown().await;
}

/// Resolve the `nix3code` binary at runtime (never via compile-time `env!`, which bakes the
/// compile slot path into the test binary and breaks relocated/sandboxed `nextest` runs).
fn nix3code_bin() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("CARGO_BIN_EXE_nix3code") {
        return std::path::PathBuf::from(p);
    }
    let exe = std::env::current_exe().expect("current_exe");
    for ancestor in exe.ancestors().skip(1) {
        let candidate = ancestor.join(format!("nix3code{}", std::env::consts::EXE_SUFFIX));
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!(
        "CARGO_BIN_EXE_nix3code not set and nix3code binary not found above {}",
        exe.display()
    );
}

#[tokio::test]
async fn mcp_bridge_binary_executes_signed_stdio_jsonrpc() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let w = world("bridge").await;
    let proj = w.dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = w.server.engine.add_project(&proj, "repo").unwrap();
    let acc = w
        .server
        .engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let tid = w
        .server
        .engine
        .create_thread(&pid, &acc, "Initial title", "haiku")
        .unwrap();

    let grant = w
        .server
        .mint_agent_run(&tid, Duration::from_secs(60))
        .unwrap();
    let creds_path = w.dir.join("bridge-creds.json");
    let creds = nc_server::mcp::BridgeCreds {
        addr: w.addr.to_string(),
        thread_id: tid.clone(),
        token: grant.token.clone(),
        key_hex: hex::encode(grant.key.to_bytes()),
    };
    std::fs::write(&creds_path, serde_json::to_vec(&creds).unwrap()).unwrap();

    let mut child = tokio::process::Command::new(nix3code_bin())
        .arg("mcp-bridge")
        .env(nc_server::mcp::BRIDGE_CREDS_ENV, &creds_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();

    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
    stdin
        .write_all(format!("{init}\n").as_bytes())
        .await
        .unwrap();
    let line1 = stdout.next_line().await.unwrap().unwrap();
    let v1: Value = serde_json::from_str(&line1).unwrap();
    assert_eq!(v1["result"]["serverInfo"]["name"], "nix3code");

    let rename = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "thread_set_title",
            "arguments": { "title": "Renamed over stdio bridge" }
        }
    });
    stdin
        .write_all(format!("{rename}\n").as_bytes())
        .await
        .unwrap();
    let line2 = stdout.next_line().await.unwrap().unwrap();
    let v2: Value = serde_json::from_str(&line2).unwrap();
    assert_eq!(v2["result"]["isError"], false);
    assert_eq!(
        w.server.engine.thread(&tid).unwrap().unwrap().thread.title,
        "Renamed over stdio bridge"
    );

    drop(stdin);
    let status = child.wait().await.unwrap();
    assert!(status.success());
    w.server.engine.shutdown().await;
}

#[tokio::test]
async fn engine_auto_wires_mcp_bridge_and_revokes_token_on_session_exit() {
    use std::path::PathBuf;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = std::env::temp_dir().join(format!("nc-mcp-autowire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let fake = Fake::default();
    let captured_mcp: Arc<Mutex<Vec<nc_agent::McpServerConfig>>> = Arc::new(Mutex::new(Vec::new()));

    struct RecordingLauncher {
        fake: Fake,
        captured: Arc<Mutex<Vec<nc_agent::McpServerConfig>>>,
    }
    impl Launcher for RecordingLauncher {
        fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
            *self.captured.lock().unwrap() = cfg.mcp_servers.clone();
            Ok(self.fake.launch(&cfg.start))
        }
    }

    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let engine = Engine::open(
        cfg,
        Arc::new(RecordingLauncher {
            fake: fake.clone(),
            captured: captured_mcp.clone(),
        }),
    )
    .unwrap();
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let identify: Arc<dyn Identify> = Arc::new(StaticPeer(Mutex::new(Peer {
        node: "linux.example.ts.net.".into(),
        user: None,
        tags: vec!["tag:server".into()],
    })));
    let server = Arc::new(Server::new(
        engine,
        authority,
        verifier,
        OWNER.into(),
        identify,
    ));

    let mcp_socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_socket.local_addr().unwrap();
    server.attach_mcp_bridge(mcp_addr, nix3code_bin());
    tokio::spawn(listener::serve_mcp(mcp_socket, server.clone()));

    let proj = dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = server.engine.add_project(&proj, "repo").unwrap();
    let acc = server
        .engine
        .add_account_for("claude", "personal", None, None)
        .unwrap();
    let tid = server
        .engine
        .create_thread(&pid, &acc, "Auto-wire title", "haiku")
        .unwrap();

    // Script one clean turn so the session stays alive after completing it.
    fake.script(vec![Step::Text("hello".into())]);
    server.engine.send(&tid, "run").await.unwrap();

    let mcp_cfgs = captured_mcp.lock().unwrap().clone();
    assert_eq!(mcp_cfgs.len(), 1, "expected auto-wired nix3code MCP server");
    let srv = &mcp_cfgs[0];
    assert_eq!(srv.name, "nix3code");
    assert_eq!(srv.args, vec!["mcp-bridge"]);
    let creds_path = PathBuf::from(
        srv.env
            .iter()
            .find(|(k, _)| k == nc_server::mcp::BRIDGE_CREDS_ENV)
            .map(|(_, v)| v.clone())
            .expect("NIX3CODE_MCP_CREDS env var set"),
    );
    assert!(creds_path.exists(), "0600 credentials file must exist");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&creds_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials file must be mode 0600");
    }

    // Read credentials before exit so we can verify post-exit revocation.
    let saved_creds: nc_server::mcp::BridgeCreds =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(saved_creds.thread_id, tid);

    // Spawn the exact McpServerConfig handed to the provider and call thread_set_title over stdio.
    let mut cmd = tokio::process::Command::new(&srv.command);
    cmd.args(&srv.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in &srv.env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();

    let rename = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "thread_set_title",
            "arguments": { "title": "Updated via auto-wired MCP" }
        }
    });
    stdin
        .write_all(format!("{rename}\n").as_bytes())
        .await
        .unwrap();
    let reply = stdout.next_line().await.unwrap().unwrap();
    let parsed: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(parsed["result"]["isError"], false);
    assert_eq!(
        server.engine.thread(&tid).unwrap().unwrap().thread.title,
        "Updated via auto-wired MCP"
    );
    drop(stdin);
    assert!(child.wait().await.unwrap().success());

    // Wait for the turn to settle, then archive the thread so its provider session exits.
    let deadline = Instant::now() + Duration::from_secs(5);
    while server
        .engine
        .thread(&tid)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < deadline, "turn did not finish in time");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    server.engine.archive_thread(&tid, true).await.unwrap();

    // Give the pump task a moment to observe Exited and drop McpSessionGuard.
    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    while creds_path.exists() {
        assert!(
            Instant::now() < cleanup_deadline,
            "credentials file was not removed when session exited"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Replaying the saved token/key after session exit must be rejected with 401 UNAUTHORIZED.
    let key = FileKey::from_bytes(&hex::decode(&saved_creds.key_hex).unwrap()).unwrap();
    let (st, _) = post_mcp(
        mcp_addr,
        &key,
        &saved_creds.token,
        &tid,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    server.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
