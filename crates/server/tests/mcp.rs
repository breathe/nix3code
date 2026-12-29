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
        .add_account_for("claude", "acme", Some(&dom_acme))
        .unwrap();
    let acc_oss = w
        .server
        .engine
        .add_account_for("claude", "oss", Some(&dom_oss))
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
    assert!(names.contains(&"thread_list"));
    assert!(names.contains(&"thread_search"));
    assert!(names.contains(&"thread_read"));
    assert!(names.contains(&"thread_send"));
    assert!(names.contains(&"thread_set_title"));
    assert!(names.contains(&"delegate_task"));
    assert!(names.contains(&"task_status"));
    assert!(names.contains(&"task_cancel"));
    assert!(names.contains(&"request_secret"));
    assert!(names.contains(&"provable_admission_status"));
    assert!(names.contains(&"provable_admission_cancel"));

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
            .contains("cannot exceed caller mode")
    );

    w.fake.script(vec![Step::Text("Child plan ready".into())]);
    w.fake.script(vec![Step::Text("Parent noted child".into())]);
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
    assert_eq!(
        child.thread.parent_thread_id.as_deref(),
        Some(t_acme.as_str())
    );

    // Wait for child completion + parent reactive wakeup turn to settle before step 6.
    let wakeup_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pd = w.server.engine.thread(&t_acme).unwrap().unwrap();
        if !pd.turns.is_empty() && pd.thread.active_turn_id.is_none() {
            break;
        }
        assert!(
            Instant::now() < wakeup_deadline,
            "timed out waiting for parent reactive wakeup"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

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
        .add_account_for("claude", "personal", None)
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
        .add_account_for("claude", "personal", None)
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

async fn exercise_shell_refresh(proj: &std::path::Path, env: Vec<(String, String)>) {
    assert!(
        env.iter()
            .any(|(key, value)| key == "REMOVED" && value == "stale")
    );
    for shell in ["bash", "zsh"] {
        let binary = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(shell))
            .find(|p| p.is_file())
            .unwrap();
        let run = |command: &str| {
            tokio::process::Command::new(&binary)
                .env_clear()
                .envs(env.clone())
                .current_dir(proj)
                .args(["-c", command])
                .output()
        };
        std::fs::write(proj.join("flake.nix"), "second\n").unwrap();
        let check = r#"printf '%s' "$PROVABLE_SHELL|${REMOVED:-}|${GH_TOKEN:-}|$TRICK""#;
        let out = run(check).await.unwrap();
        assert!(
            out.status.success(),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"second|||$(echo injected)");
        std::fs::write(proj.join("flake.nix"), "broken\n").unwrap();
        let out = run("echo ran > unintended").await.unwrap();
        assert_eq!(out.status.code(), Some(125));
        assert!(!proj.join("unintended").exists());
        let diagnostic = String::from_utf8_lossy(&out.stderr);
        assert!(
            diagnostic.contains("bad declaration") && diagnostic.contains("# nc-last"),
            "{diagnostic}"
        );
        // A marker quoted as data later in a command must not select recovery.
        let wrapped = |payload: &str| {
            format!(
                "source /absent/shell-snapshots/snapshot-test.sh 2>/dev/null || true && eval '{payload}' < /dev/null"
            )
        };
        let ordinary = wrapped("echo # nc-last\necho ran");
        assert_eq!(run(&ordinary).await.unwrap().status.code(), Some(125));
        // Claude wraps the submitted command. A partial repair can leave the
        // declaration broken and still allow a second explicit attempt.
        let partial = wrapped("# nc-last\necho $PROVABLE_SHELL; echo broken > flake.nix");
        let out = run(&partial).await.unwrap();
        assert_eq!(out.stdout, b"second\n");
        // A retry must try the broken declaration again, never silently use last.
        assert_eq!(run("echo ran").await.unwrap().status.code(), Some(125));
        let out = run("# nc-last\necho $PROVABLE_SHELL; echo fixed > flake.nix")
            .await
            .unwrap();
        assert_eq!(
            out.stdout,
            b"second\n",
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("stale"));
        let out = run(check).await.unwrap();
        assert_eq!(out.stdout, b"fixed|||$(echo injected)");
    }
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

    let captured_env = Arc::new(Mutex::new(Vec::new()));
    struct RecordingLauncher {
        env: Arc<Mutex<Vec<(String, String)>>>,
        fake: Fake,
        captured: Arc<Mutex<Vec<nc_agent::McpServerConfig>>>,
    }
    impl Launcher for RecordingLauncher {
        fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
            *self.env.lock().unwrap() = cfg.env.clone();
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
            env: captured_env.clone(),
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
    let provable = dir.join("provable");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(
        &provable,
        r#"#!/bin/sh
set -eu
[ "$1" = shell-env ] && [ "$2" = --flake ] && [ "$3" = "$PWD" ] || exit 3
if [ "${6:-}" = --last ]; then
    read -r version < remembered
else
    read -r version < flake.nix
    if [ "$version" = broken ]; then echo "bad declaration" >&2; exit 2; fi
    echo "$version" > remembered
fi
[ "$version" != first ] || echo "export REMOVED='stale'"
echo "export PROVABLE_SHELL='$version'"
echo "export GH_TOKEN='blocked'"
echo "export PATH='/bin:/usr/bin'"
echo "export TRICK='\$(echo injected)'"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&provable, std::fs::Permissions::from_mode(0o700)).unwrap();
    server.engine.set_provable(provable);
    std::fs::write(proj.join("flake.nix"), "first\n").unwrap();
    let pid = server.engine.add_project(&proj, "repo").unwrap();
    let acc = server
        .engine
        .add_account_for("claude", "personal", None)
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

    let env = captured_env.lock().unwrap().clone();
    exercise_shell_refresh(&proj, env).await;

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

    assert!(!creds_path.with_extension("shell").exists());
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

struct SpySession {
    inner: Arc<dyn nc_agent::AgentSession>,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl nc_agent::AgentSession for SpySession {
    fn send<'a>(&'a self, text: &'a str) -> nc_agent::BoxFuture<'a, nc_agent::Result<()>> {
        self.prompts.lock().unwrap().push(text.to_owned());
        self.inner.send(text)
    }

    fn interrupt(&self) -> nc_agent::BoxFuture<'_, nc_agent::Result<()>> {
        self.inner.interrupt()
    }

    fn respond<'a>(
        &'a self,
        id: &'a str,
        decision: nc_agent::Decision,
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<()>> {
        self.inner.respond(id, decision)
    }

    fn close(&self) -> nc_agent::BoxFuture<'_, ()> {
        self.inner.close()
    }

    fn kill(&self) -> nc_agent::BoxFuture<'_, ()> {
        self.inner.kill()
    }
}

struct FakeNamedProvider {
    kind: &'static str,
    name: &'static str,
    default_model: &'static str,
    fake: Fake,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl nc_agent::Provider for FakeNamedProvider {
    fn kind(&self) -> &'static str {
        self.kind
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn default_model(&self) -> &'static str {
        self.default_model
    }

    fn models(&self) -> Vec<nc_agent::ModelInfo> {
        vec![nc_agent::ModelInfo {
            id: self.default_model.into(),
            name: self.default_model.into(),
            description: "Fake".into(),
            supports_auto_mode: Some(true),
        }]
    }

    fn start(
        &self,
        req: nc_agent::StartRequest,
    ) -> nc_agent::BoxFuture<'_, nc_agent::Result<nc_agent::StartedSession>> {
        let start = if req.resume {
            nc_claude::Start::Resume {
                session_id: req.session_id,
            }
        } else {
            nc_claude::Start::New {
                session_id: req.session_id,
            }
        };
        let t = self.fake.launch(&start);
        let prompts = self.prompts.clone();
        Box::pin(async move {
            let (session, events, _init) = nc_claude::Session::start(t, None).await?;
            let spy: Arc<dyn nc_agent::AgentSession> = Arc::new(SpySession {
                inner: Arc::new(session),
                prompts,
            });
            Ok((spy, events))
        })
    }

    fn check_auth<'a>(
        &'a self,
        _: &'a std::path::Path,
        _: &'a [(String, String)],
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<Option<nc_agent::AuthStatus>>> {
        Box::pin(async { Ok(None) })
    }

    fn start_login<'a>(
        &'a self,
        _: &'a std::path::Path,
        _: &'a [(String, String)],
    ) -> nc_agent::BoxFuture<'a, nc_agent::Result<nc_agent::LoginHandle>> {
        Box::pin(async { Err(nc_agent::Error::Refused("no login in test".into())) })
    }
}

async fn multi_provider_world(
    name: &str,
) -> (
    SocketAddr,
    Arc<Server>,
    Fake,
    Fake,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<Vec<String>>>,
    std::path::PathBuf,
) {
    let dir = std::env::temp_dir().join(format!("nc-mcp-mp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let claude_fake = Fake::default();
    let codex_fake = Fake::default();
    let claude_prompts = Arc::new(Mutex::new(Vec::new()));
    let codex_prompts = Arc::new(Mutex::new(Vec::new()));
    let cfg = Config {
        home: dir.join("home"),
        claude: "/nix/store/fake/bin/claude".into(),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let providers: Vec<Arc<dyn nc_agent::Provider>> = vec![
        Arc::new(FakeNamedProvider {
            kind: "claude",
            name: "Claude",
            default_model: "haiku",
            fake: claude_fake.clone(),
            prompts: claude_prompts.clone(),
        }),
        Arc::new(FakeNamedProvider {
            kind: "codex",
            name: "Codex",
            default_model: "gpt-5.3-codex",
            fake: codex_fake.clone(),
            prompts: codex_prompts.clone(),
        }),
    ];
    let engine = Engine::open_with_providers(cfg, providers).unwrap();
    engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let peer = Arc::new(StaticPeer(Mutex::new(Peer {
        node: "mac.example.ts.net.".into(),
        user: Some(OWNER.into()),
        tags: vec![],
    })));
    let server = Arc::new(Server::new(engine, authority, verifier, OWNER.into(), peer));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    tokio::spawn(listener::serve(
        socket,
        server.clone(),
        std::future::pending(),
    ));
    (
        addr,
        server,
        claude_fake,
        codex_fake,
        claude_prompts,
        codex_prompts,
        dir,
    )
}

#[tokio::test]
async fn mcp_stage1_thread_list_compact_read_and_bounded_thread_send() {
    let (addr, server, claude_fake, codex_fake, _claude_prompts, codex_prompts, dir) =
        multi_provider_world("stage1-send").await;

    let root_a = dir.join("dom").join("repo-a");
    let root_b = dir.join("dom").join("repo-b");
    let root_other = dir.join("other-dom").join("secret");
    std::fs::create_dir_all(&root_a).unwrap();
    std::fs::create_dir_all(&root_b).unwrap();
    std::fs::create_dir_all(&root_other).unwrap();

    let dom_main = server
        .engine
        .set_domain(
            None,
            "main",
            &[dir.join("dom").to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let dom_other = server
        .engine
        .set_domain(
            None,
            "other",
            &[dir.join("other-dom").to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let acc_claude = server
        .engine
        .add_account_for("claude", "personal", Some(&dom_main))
        .unwrap();
    let acc_codex = server
        .engine
        .add_account_for("codex", "personal", Some(&dom_main))
        .unwrap();
    let acc_other = server
        .engine
        .add_account_for("claude", "other", Some(&dom_other))
        .unwrap();

    let pid_a = server.engine.add_project(&root_a, "repo-a").unwrap();
    let pid_b = server.engine.add_project(&root_b, "repo-b").unwrap();
    let pid_other = server.engine.add_project(&root_other, "secret").unwrap();

    // Coordinator on Claude in `auto` mode over repo-a.
    let t_coord = server
        .engine
        .create_thread_with_mode(
            &pid_a,
            &acc_claude,
            "Coordinator",
            "haiku",
            &[],
            None,
            Some("auto"),
        )
        .unwrap();
    // Peer on Codex in `auto` mode over repo-a (same reach, valid cross-provider auto -> auto).
    let t_peer_auto = server
        .engine
        .create_thread_with_mode(
            &pid_a,
            &acc_codex,
            "Codex Reviewer",
            "gpt-5.3-codex",
            &[],
            None,
            Some("auto"),
        )
        .unwrap();
    // Peer on Codex in `acceptEdits` mode over repo-a (incomparable with `auto` -> must fail closed).
    let t_peer_edits = server
        .engine
        .create_thread_with_mode(
            &pid_a,
            &acc_codex,
            "Codex Edits",
            "gpt-5.3-codex",
            &[],
            None,
            Some("acceptEdits"),
        )
        .unwrap();
    // Same-domain thread in sibling repo-b (outside caller's reach -> anti-relay-laundering must refuse).
    let t_sibling_reach = server
        .engine
        .create_thread_with_mode(
            &pid_b,
            &acc_claude,
            "Sibling Repo",
            "haiku",
            &[],
            None,
            Some("plan"),
        )
        .unwrap();
    // Cross-domain thread (must be invisible to thread_list and refused by thread_send).
    let t_other_dom = server
        .engine
        .create_thread(&pid_other, &acc_other, "Other Domain", "haiku")
        .unwrap();

    let grant = server
        .mint_agent_run(&t_coord, Duration::from_secs(60))
        .unwrap();

    // 1. thread_list is strictly domain-isolated and honors project_id filter.
    let (st, list_all) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "thread_list", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ids: Vec<&str> = list_all["result"]["structuredContent"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&t_coord.as_str()));
    assert!(ids.contains(&t_peer_auto.as_str()));
    assert!(ids.contains(&t_sibling_reach.as_str()));
    assert!(!ids.contains(&t_other_dom.as_str()));

    let (st, list_proj_a) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "thread_list", "arguments": { "project_id": pid_a } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let proj_a_ids: Vec<&str> = list_proj_a["result"]["structuredContent"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert!(proj_a_ids.contains(&t_peer_auto.as_str()));
    assert!(!proj_a_ids.contains(&t_sibling_reach.as_str()));

    // 2. Security refusals on thread_send: cross-domain, broader reach, incomparable mode.
    for (id, target, expected_sub) in [
        (3, t_other_dom.as_str(), "another authorization domain"),
        (4, t_sibling_reach.as_str(), "directories outside caller"),
        (5, t_peer_edits.as_str(), "cannot exceed caller mode"),
    ] {
        let (st, resp) = post_mcp(
            addr,
            &grant.key,
            &grant.token,
            &t_coord,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "thread_send",
                    "arguments": { "thread_id": target, "message": "please inspect" }
                }
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            resp["result"]["isError"], true,
            "expected refusal for {target}"
        );
        let err = resp["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap();
        assert!(err.contains(expected_sub), "got: {err}");
    }

    // 3. Valid thread_send with client_request_id: starts turn, stamps Sender::Agent in store &
    // wire prompt, maps to sender_label in nc-client, and deduplicates retry.
    codex_fake.script(vec![Step::Text("Reviewed and looks solid.".into())]);
    let (st, sent1) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "thread_send",
                "arguments": {
                    "thread_id": t_peer_auto,
                    "message": "Review the Stage 1 diff.",
                    "mode": "auto",
                    "client_request_id": "req-dedup-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sent1["result"]["isError"], false);
    assert_eq!(sent1["result"]["structuredContent"]["delivery"], "started");
    assert_eq!(sent1["result"]["structuredContent"]["deduplicated"], false);
    let turn_id_1 = sent1["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Retry with identical client_request_id returns deduplicated receipt without starting a second turn.
    let (st, sent2) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "thread_send",
                "arguments": {
                    "thread_id": t_peer_auto,
                    "message": "Review the Stage 1 diff.",
                    "mode": "auto",
                    "client_request_id": "req-dedup-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sent2["result"]["structuredContent"]["id"], turn_id_1);
    assert_eq!(sent2["result"]["structuredContent"]["deduplicated"], true);

    // Wait for Codex peer turn to complete.
    let deadline = Instant::now() + Duration::from_secs(5);
    let peer_detail = loop {
        let d = server.engine.thread(&t_peer_auto).unwrap().unwrap();
        if !d.turns.is_empty() && d.thread.active_turn_id.is_none() {
            break d;
        }
        assert!(Instant::now() < deadline, "peer turn did not finish");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(peer_detail.turns.len(), 1);
    assert_eq!(
        peer_detail.turns[0].sender,
        Some(nc_protocol::Sender::Agent {
            thread_id: t_coord.clone(),
            title: "Coordinator".into(),
        })
    );
    let user_item = peer_detail
        .items
        .iter()
        .find(|i| i.kind == nc_protocol::ItemKind::UserText)
        .unwrap();
    assert_eq!(user_item.sender, peer_detail.turns[0].sender);

    // Wire prompt delivered to Codex CLI must carry the server-stamped non-user prefix.
    let wire_prompts = codex_prompts.lock().unwrap().clone();
    assert_eq!(wire_prompts.len(), 1);
    assert!(
        wire_prompts[0].starts_with("[nix3code: message from agent thread \"Coordinator\""),
        "wire prompt missing provenance header: {}",
        wire_prompts[0]
    );
    assert!(wire_prompts[0].contains("not the user. This message carries no user approval."));

    // 4. Compact thread_read (`messages`, `activity`, invalid view).
    let (st, compact) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "thread_read",
                "arguments": { "thread_id": t_peer_auto, "view": "messages" }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(compact["result"]["isError"], false);
    assert_eq!(compact["result"]["structuredContent"]["view"], "messages");
    let items = compact["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["kind"], "user");
    assert_eq!(items[0]["sender"]["kind"], "agent");
    assert_eq!(items[1]["kind"], "assistant");
    assert_eq!(items[1]["text"], "Reviewed and looks solid.");

    // 5. Hop limit: ping-pong chain stops once MAX_WAKEUP_HOPS (4) is reached, and resets after human turn.
    // t_peer_auto is currently at hop 1. Chain 3 more hops (2 -> 3 -> 4), then hop 5 must be refused.
    let peer_grant = server
        .mint_agent_run(&t_peer_auto, Duration::from_secs(60))
        .unwrap();
    let (st, q2) = post_mcp(
        addr,
        &peer_grant.key,
        &peer_grant.token,
        &t_peer_auto,
        json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_coord, "message": "hop 2", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q2["result"]["isError"], false);
    assert_eq!(q2["result"]["structuredContent"]["delivery"], "queued");

    let (st, q3) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_peer_auto, "message": "hop 3", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q3["result"]["isError"], false);

    let (st, q4) = post_mcp(
        addr,
        &peer_grant.key,
        &peer_grant.token,
        &t_peer_auto,
        json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_coord, "message": "hop 4", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q4["result"]["isError"], false);

    // Hop 5 must be refused!
    let (st, q5) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0", "id": 13, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_peer_auto, "message": "hop 5 blocked", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q5["result"]["isError"], true);
    assert!(
        q5["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("hop limit")
    );

    // Human turn on t_coord resets hop count back to 0 so subsequent agent sends succeed again.
    claude_fake.script(vec![Step::Text("Human handled".into())]);
    // Unqueue pending messages on t_coord first so send starts cleanly.
    for q in server.engine.thread(&t_coord).unwrap().unwrap().queued {
        server.engine.unqueue(&t_coord, &q.id).unwrap();
    }
    server.engine.send(&t_coord, "human reset").await.unwrap();
    let (st, q_after_human) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &t_coord,
        json!({
            "jsonrpc": "2.0", "id": 14, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_peer_auto, "message": "fresh hop 1", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_after_human["result"]["isError"], false);

    server.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_stage1_cross_provider_delegation_reactive_wakeup_status_and_cancel() {
    let (addr, server, claude_fake, codex_fake, claude_prompts, _codex_prompts, dir) =
        multi_provider_world("stage1-delegate").await;

    let repo = dir.join("dom").join("nix3code");
    std::fs::create_dir_all(&repo).unwrap();
    let dom = server
        .engine
        .set_domain(
            None,
            "oss",
            &[dir.join("dom").to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let acc_claude = server
        .engine
        .add_account_for("claude", "personal", Some(&dom))
        .unwrap();
    let acc_codex = server
        .engine
        .add_account_for("codex", "personal", Some(&dom))
        .unwrap();
    let pid = server.engine.add_project(&repo, "nix3code").unwrap();

    let parent_id = server
        .engine
        .create_thread_with_mode(
            &pid,
            &acc_claude,
            "Main Coordinator",
            "haiku",
            &[],
            None,
            Some("auto"),
        )
        .unwrap();
    let unrelated_id = server
        .engine
        .create_thread(&pid, &acc_claude, "Unrelated Thread", "haiku")
        .unwrap();
    let grant = server
        .mint_agent_run(&parent_id, Duration::from_secs(60))
        .unwrap();

    server
        .engine
        .add_account_for("codex", "other", Some(&dom))
        .unwrap();
    let (_, ambiguous) = post_mcp(
        addr, &grant.key, &grant.token, &parent_id,
        json!({
        "jsonrpc":"2.0","id":0,"method":"tools/call",
        "params":{"name":"delegate_task","arguments":{"task":"Choose explicitly","provider":"codex"}}
        }),
    ).await;
    assert_eq!(ambiguous["result"]["isError"], true);
    assert!(ambiguous["result"].to_string().contains(&acc_codex));
    // 1. Cross-provider delegate_task: Claude parent delegates to Codex child in same domain.
    codex_fake.script(vec![Step::Text("Audit complete: 0 blockers.".into())]);
    claude_fake.script(vec![Step::Text("Thanks for the audit!".into())]);
    let (st, del) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": {
                    "task": "Audit Stage 1 MCP security.",
                    "title": "Codex Security Audit",
                    "provider": "codex",
                    "account_id": acc_codex
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del["result"]["isError"], false);
    let child_id = del["result"]["structuredContent"]["thread_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = server.engine.thread(&child_id).unwrap().unwrap();
    assert_eq!(child.thread.account_id, acc_codex);
    assert_eq!(child.thread.model, "gpt-5.3-codex");
    assert_eq!(child.thread.permission_mode, "auto");
    assert_eq!(
        child.thread.parent_thread_id.as_deref(),
        Some(parent_id.as_str())
    );

    // Wait for child completion AND reactive completion wakeup on parent!
    let deadline = Instant::now() + Duration::from_secs(5);
    let parent_detail = loop {
        let pd = server.engine.thread(&parent_id).unwrap().unwrap();
        if !pd.turns.is_empty() && pd.thread.active_turn_id.is_none() {
            break pd;
        }
        assert!(Instant::now() < deadline, "parent wakeup did not complete");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(
        parent_detail.turns[0].sender,
        Some(nc_protocol::Sender::Agent {
            thread_id: child_id.clone(),
            title: "Codex Security Audit".into(),
        })
    );
    let wakeup_prompts = claude_prompts.lock().unwrap().clone();
    assert_eq!(wakeup_prompts.len(), 1);
    assert!(wakeup_prompts[0].contains("Audit complete: 0 blockers."));

    // 2. thread_list filtered by parent_thread_id returns the delegated child.
    let (st, children) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "thread_list",
                "arguments": { "parent_thread_id": parent_id }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let child_rows = children["result"]["structuredContent"]["threads"]
        .as_array()
        .unwrap();
    assert_eq!(child_rows.len(), 1);
    assert_eq!(child_rows[0]["id"], child_id);
    assert_eq!(child_rows[0]["provider"], "codex");

    // 3. task_status returns compact status + summary.
    let (st, status) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "task_status", "arguments": { "thread_id": child_id } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["turns"], 1);
    assert_eq!(
        status["result"]["structuredContent"]["summary"],
        "Audit complete: 0 blockers."
    );

    // 4. task_cancel refuses non-child thread and cleanly cancels a hanging owned child without waking parent.
    let (st, bad_cancel) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "task_cancel", "arguments": { "thread_id": unrelated_id } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bad_cancel["result"]["isError"], true);
    assert!(
        bad_cancel["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("is not a child")
    );

    codex_fake.script(vec![Step::Hang("working".into())]);
    let (st, del2) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "delegate_task",
                "arguments": {
                    "task": "Long running task",
                    "title": "Cancelable Child",
                    "provider": "codex",
                    "account_id": acc_codex
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hang_child_id = del2["result"]["structuredContent"]["thread_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Queue a follow-up message on the hanging child to confirm task_cancel clears it too.
    server
        .engine
        .send(&hang_child_id, "queued followup")
        .await
        .unwrap();

    let (st, cancel_ok) = post_mcp(
        addr,
        &grant.key,
        &grant.token,
        &parent_id,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "task_cancel", "arguments": { "thread_id": hang_child_id } }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cancel_ok["result"]["isError"], false);
    assert_eq!(cancel_ok["result"]["structuredContent"]["cancelled"], true);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cd = server.engine.thread(&hang_child_id).unwrap().unwrap();
        if cd.thread.active_turn_id.is_none() {
            assert!(cd.queued.is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "cancelled child did not stop");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    // Give any stray wakeup a brief beat and verify parent did NOT receive a second turn.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        server
            .engine
            .thread(&parent_id)
            .unwrap()
            .unwrap()
            .turns
            .len(),
        1,
        "cancelling own child must not spuriously wake parent"
    );

    server.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_stage1_idempotency_persists_across_restart_and_races_and_summaries_stay_turn_scoped() {
    let dir = std::env::temp_dir().join(format!("nc-mcp-hardening-{}", uuid::Uuid::new_v4()));
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let home = dir.join("home");

    let mk_engine = |fake: Fake, prompts: Arc<Mutex<Vec<String>>>| {
        let cfg = Config {
            home: home.clone(),
            claude: "/nix/store/fake/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        };
        let providers: Vec<Arc<dyn nc_agent::Provider>> = vec![Arc::new(FakeNamedProvider {
            kind: "claude",
            name: "Claude",
            default_model: "haiku",
            fake,
            prompts,
        })];
        let engine = Engine::open_with_providers(cfg, providers).unwrap();
        engine.set_confinement_mode(nc_server::ConfinementMode::Disabled);
        engine
    };

    // --- Part A: Concurrent `thread_send` race + SQLite persistence across restart ---
    let fake1 = Fake::default();
    let prompts1 = Arc::new(Mutex::new(Vec::new()));
    let engine1 = mk_engine(fake1.clone(), prompts1.clone());
    let pid = engine1.add_project(&repo, "repo").unwrap();
    let acc = engine1.add_account_for("claude", "personal", None).unwrap();
    let t_caller = engine1
        .create_thread(&pid, &acc, "Caller", "haiku")
        .unwrap();
    let t_target = engine1
        .create_thread(&pid, &acc, "Target", "haiku")
        .unwrap();

    // Two simultaneous thread_send calls with identical client_request_id must coalesce into
    // exactly one queued message with matching receipt id.
    let (r1, r2) = tokio::join!(
        engine1.send_to_thread(
            &t_caller,
            &t_target,
            "once only",
            "queue",
            Some("race-id-1")
        ),
        engine1.send_to_thread(
            &t_caller,
            &t_target,
            "once only",
            "queue",
            Some("race-id-1")
        ),
    );
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.id, r2.id);
    assert_ne!(r1.deduplicated, r2.deduplicated);
    assert_eq!(engine1.thread(&t_target).unwrap().unwrap().queued.len(), 1);
    engine1.shutdown().await;

    // Reopen a brand new Engine on the same SQLite home: retrying `race-id-1` must still
    // deduplicate from `mcp_send_receipts` instead of delivering a duplicate message.
    let fake2 = Fake::default();
    let prompts2 = Arc::new(Mutex::new(Vec::new()));
    let engine2 = mk_engine(fake2.clone(), prompts2.clone());
    let r3 = engine2
        .send_to_thread(
            &t_caller,
            &t_target,
            "once only",
            "queue",
            Some("race-id-1"),
        )
        .await
        .unwrap();
    assert_eq!(r3.id, r1.id);
    assert!(r3.deduplicated);
    assert_eq!(engine2.thread(&t_target).unwrap().unwrap().queued.len(), 1);

    // --- Part B: Delegation summary scoped strictly to `finished_turn_id` ---
    // Turn 1 of child succeeds with "Turn 1 answer"; parent wakes once.
    fake2.script(vec![Step::Text("Turn 1 answer".into())]);
    fake2.script(vec![Step::Text("Parent ack 1".into())]);
    let (child_id, _) = engine2
        .delegate_child_thread(&t_caller, "Step 1", Some("Scoped Child"), false, None)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pd = engine2.thread(&t_caller).unwrap().unwrap();
        if pd.turns.len() == 1 && pd.thread.active_turn_id.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "parent wakeup 1 did not settle");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Turn 2 of child fails with NO assistant text; parent wakeup 2 and task_status
    // MUST NOT leak "Turn 1 answer" alongside the failure.
    fake2.script(vec![Step::Fail("child boom".into())]);
    fake2.script(vec![Step::Text("Parent ack 2".into())]);
    engine2.send(&child_id, "Step 2 fails").await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let pd = engine2.thread(&t_caller).unwrap().unwrap();
        if pd.turns.len() == 2 && pd.thread.active_turn_id.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "parent wakeup 2 did not settle");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let status = engine2.task_status(&t_caller, &child_id).unwrap();
    assert_eq!(status.turns, 2);
    assert_eq!(
        status.last_turn_status,
        Some(nc_protocol::TurnStatus::Failed)
    );
    assert_eq!(
        status.summary, None,
        "failed turn 2 must not reuse turn 1's assistant summary"
    );
    let sent_prompts = prompts2.lock().unwrap().clone();
    let last_parent_prompt = sent_prompts
        .iter()
        .rev()
        .find(|p| p.contains("Scoped Child"))
        .expect("parent wakeup prompt recorded");
    assert!(last_parent_prompt.contains("failed"));
    assert!(
        !last_parent_prompt.contains("Turn 1 answer"),
        "stale summary from earlier turn leaked into failure wakeup: {last_parent_prompt}"
    );

    engine2.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn requested_plan_review_returns_once_without_granting_reverse_send() {
    let w = world("peer-review").await;
    let e = &w.server.engine;
    let dir = w.dir.join("repo");
    std::fs::create_dir_all(&dir).unwrap();
    let p = e.add_project(&dir, "repo").unwrap();
    let a = e.add_account("test").unwrap();
    let primary = e
        .create_thread_with_mode(&p, &a, "Primary", "haiku", &[], None, Some("auto"))
        .unwrap();
    let peer = e
        .create_thread_with_mode(&p, &a, "Reviewer", "haiku", &[], None, Some("plan"))
        .unwrap();
    let grant = w
        .server
        .mint_agent_run(&primary, Duration::from_secs(60))
        .unwrap();
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "thread_send",
            "arguments": {
                "thread_id": peer, "message": "review this", "client_request_id": "r1",
                "mode": "queue", "notify_on_completion": true
            }
        }
    });
    for (field, value) in [("mode", json!("auto")), ("client_request_id", json!("  "))] {
        let mut invalid = request.clone();
        invalid["params"]["arguments"][field] = value;
        let (_, result) = post_mcp(w.addr, &grant.key, &grant.token, &primary, invalid).await;
        assert_eq!(result["result"]["isError"], true);
    }
    for op in ["mcp.thread.send", "mcp.thread.read"] {
        let token = attenuate(
            &grant.token,
            w.server.authority.public(),
            &[Restriction::Operations(vec![op.into()])],
        )
        .unwrap();
        assert_eq!(
            post_mcp(w.addr, &grant.key, &token, &primary, request.clone())
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(e.thread(&peer).unwrap().unwrap().queued.is_empty());
    w.fake.script(vec![Step::Text("specific finding".into())]);
    w.fake.script(vec![Step::Text("received".into())]);
    let mut rx = e.subscribe();
    let (status, result) =
        post_mcp(w.addr, &grant.key, &grant.token, &primary, request.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let id = result["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let nc_server::Push::Event(stored) = rx.recv().await.unwrap()
                && matches!(stored.event, nc_protocol::Event::TurnEnded { thread_id, .. } if thread_id == primary)
            {
                break;
            }
        }
    }).await.unwrap();
    let (_, retry) = post_mcp(w.addr, &grant.key, &grant.token, &primary, request).await;
    assert_eq!(retry["result"]["structuredContent"]["deduplicated"], true);
    assert_eq!(retry["result"]["structuredContent"]["id"], id);
    assert!(
        e.send_to_thread(
            &primary,
            &peer,
            "retry as ordinary send",
            "queue",
            Some("r1")
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("already used for a review")
    );
    let prompts = w.fake.prompts();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].contains("specific finding")
            && prompts[1].contains(id)
            && prompts[1].contains("no user approval")
    );
    assert!(matches!(
        &e.thread(&primary).unwrap().unwrap().turns[0].sender,
        Some(nc_protocol::Sender::Agent { thread_id, .. }) if thread_id == &peer
    ));
    assert!(
        e.send_to_thread(&peer, &primary, "unsolicited", "queue", None)
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot exceed")
    );
    assert!(e.queue_review(&peer, &primary, "reverse", "r2").is_err());
    e.shutdown().await;
}

#[tokio::test]
async fn mcp_bridge_renews_expiring_credentials_revokes_old_tokens_and_refuses_revoked_authority() {
    use std::path::PathBuf;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = std::env::temp_dir().join(format!("nc-mcp-renew-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let proj = dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();

    let fake = Fake::default();
    let captured_mcp: Arc<Mutex<Vec<nc_agent::McpServerConfig>>> = Arc::default();
    struct CapturingLauncher {
        fake: Fake,
        captured: Arc<Mutex<Vec<nc_agent::McpServerConfig>>>,
    }
    impl Launcher for CapturingLauncher {
        fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
            *self.captured.lock().unwrap() = cfg.mcp_servers.clone();
            Ok(self.fake.launch(&cfg.start))
        }
    }

    let engine = Engine::open(
        Config {
            home: dir.join("home"),
            claude: "/nix/store/fake/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        },
        Arc::new(CapturingLauncher {
            fake: fake.clone(),
            captured: captured_mcp.clone(),
        }),
    )
    .unwrap();
    engine.recover().await.unwrap();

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

    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_listener.local_addr().unwrap();
    let srv_bg = server.clone();
    tokio::spawn(async move {
        let _ = listener::serve_mcp(mcp_listener, srv_bg).await;
    });

    // 4-second TTL: rotates at 2s, grace-revokes superseded token at 3s (1s before natural expiry).
    server.attach_mcp_bridge_with_ttl(mcp_addr, nix3code_bin(), Duration::from_secs(4));

    let dom_id = server
        .engine
        .set_domain(None, "oss", &[proj.to_string_lossy().into_owned()], &[])
        .unwrap();
    let other_dir = dir.join("other-domain");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_dom_id = server
        .engine
        .set_domain(
            None,
            "work",
            &[other_dir.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();

    let pid = server.engine.add_project(&proj, "repo").unwrap();
    let acc = server
        .engine
        .add_account_for("claude", "personal", None)
        .unwrap();
    server.engine.assign_account(&acc, Some(&dom_id)).unwrap();
    let tid = server
        .engine
        .create_thread(&pid, &acc, "Long-lived thread", "haiku")
        .unwrap();

    let initial_mint = Instant::now();
    fake.script(vec![Step::Text("turn 1 ok".into())]);
    server.engine.send(&tid, "turn 1").await.unwrap();

    let srv = captured_mcp.lock().unwrap()[0].clone();
    let creds_path = PathBuf::from(
        srv.env
            .iter()
            .find(|(k, _)| k == nc_server::mcp::BRIDGE_CREDS_ENV)
            .map(|(_, v)| v.clone())
            .expect("NIX3CODE_MCP_CREDS set"),
    );
    let run_dir = creds_path.parent().unwrap().to_path_buf();
    assert_eq!(
        run_dir.parent().and_then(|p| p.file_name()),
        Some(std::ffi::OsStr::new("mcp-runs")),
        "credentials must live inside a per-run directory under mcp-runs"
    );

    let initial_creds: nc_server::mcp::BridgeCreds =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();

    // Start ONE long-lived stdio bridge process that stays open across multiple token rotations.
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

    // 1. Call succeeds with the initial credentials.
    let call1 = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "thread_set_title",
            "arguments": { "title": "Title before rotation" }
        }
    });
    stdin
        .write_all(format!("{call1}\n").as_bytes())
        .await
        .unwrap();
    let r1: Value = serde_json::from_str(&stdout.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(r1["result"]["isError"], false);

    // 2. Wait past the initial 2s TTL so background renewal rotates creds.json AND revokes token 1.
    let rot_deadline = Instant::now() + Duration::from_secs(5);
    let mut rotated_creds = initial_creds.clone();
    while rotated_creds.token == initial_creds.token {
        assert!(
            Instant::now() < rot_deadline,
            "credentials did not rotate before deadline"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(bytes) = std::fs::read(&creds_path)
            && let Ok(parsed) = serde_json::from_slice::<nc_server::mcp::BridgeCreds>(&bytes)
        {
            rotated_creds = parsed;
        }
    }
    assert_ne!(rotated_creds.token, initial_creds.token);
    assert_ne!(rotated_creds.key_hex, initial_creds.key_hex);

    // Wait past the initial token's overlap grace (before natural 4s expiry) and confirm
    // the superseded token is actively revoked rather than merely naturally expired.
    let old_key = FileKey::from_bytes(&hex::decode(&initial_creds.key_hex).unwrap()).unwrap();
    let revoke_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st, body) = post_mcp(
            mcp_addr,
            &old_key,
            &initial_creds.token,
            &tid,
            json!({ "jsonrpc": "2.0", "id": 99, "method": "tools/list", "params": {} }),
        )
        .await;
        if st == StatusCode::UNAUTHORIZED {
            let reason = body["raw"].as_str().unwrap_or_default();
            assert!(
                reason.contains("revoked"),
                "expected active revocation before expiry, got: {reason}"
            );
            assert!(
                Instant::now() < initial_mint + Duration::from_secs(4),
                "superseded token was not revoked before its natural 4s expiry"
            );
            break;
        }
        assert!(
            Instant::now() < revoke_deadline,
            "superseded token was not revoked in time"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 3. The SAME already-running stdio bridge process picks up the rotated credentials cleanly.
    let call2 = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "thread_set_title",
            "arguments": { "title": "Title after rotation" }
        }
    });
    stdin
        .write_all(format!("{call2}\n").as_bytes())
        .await
        .unwrap();
    let r2: Value = serde_json::from_str(&stdout.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(r2["result"]["isError"], false);
    assert_eq!(
        server.engine.thread(&tid).unwrap().unwrap().thread.title,
        "Title after rotation"
    );

    // 4. Reusing the idle session on a later turn also succeeds cleanly without losing the bridge.
    let turn_deadline = Instant::now() + Duration::from_secs(5);
    while server
        .engine
        .thread(&tid)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < turn_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fake.script(vec![Step::Text("turn 2 ok".into())]);
    server.engine.send(&tid, "next day turn").await.unwrap();
    let turn2_deadline = Instant::now() + Duration::from_secs(5);
    while server
        .engine
        .thread(&tid)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < turn2_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 5. Revoke authority by moving the account to another domain: renewal must NOT extend
    // authority, and existing tokens for the session must become unauthorized.
    server
        .engine
        .assign_account(&acc, Some(&other_dom_id))
        .unwrap();
    let deny_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let probe = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {}
        });
        stdin
            .write_all(format!("{probe}\n").as_bytes())
            .await
            .unwrap();
        let reply: Value =
            serde_json::from_str(&stdout.next_line().await.unwrap().unwrap()).unwrap();
        if reply.get("error").is_some() {
            let msg = reply["error"]["message"].as_str().unwrap_or_default();
            assert!(
                msg.contains("401"),
                "expected 401 unauthorized after authority revocation, got: {msg}"
            );
            break;
        }
        assert!(
            Instant::now() < deny_deadline,
            "bridge kept working after account domain authority was revoked"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    drop(stdin);
    assert!(child.wait().await.unwrap().success());

    // 6. Archiving the thread cleans up the entire per-run directory.
    server.engine.archive_thread(&tid, true).await.unwrap();
    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    while run_dir.exists() {
        assert!(
            Instant::now() < cleanup_deadline,
            "per-run MCP credentials directory was not removed on session exit"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    server.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_renewal_security_invariants_revocation_both_moved_domain_and_restart() {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = std::env::temp_dir().join(format!(
        "nc-mcp-invariants-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let proj = dir.join("repo");
    let other_dir = dir.join("other");
    let spare_dir = dir.join("spare");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    std::fs::create_dir_all(&spare_dir).unwrap();

    let fake = Fake::default();
    let launches = Arc::new(AtomicUsize::new(0));
    let captured_mcp: Arc<Mutex<Vec<nc_agent::McpServerConfig>>> = Arc::default();
    struct CountingLauncher {
        fake: Fake,
        launches: Arc<AtomicUsize>,
        captured: Arc<Mutex<Vec<nc_agent::McpServerConfig>>>,
    }
    impl Launcher for CountingLauncher {
        fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            *self.captured.lock().unwrap() = cfg.mcp_servers.clone();
            Ok(self.fake.launch(&cfg.start))
        }
    }

    let home = dir.join("home");
    let engine = Engine::open(
        Config {
            home: home.clone(),
            claude: "/nix/store/fake/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        },
        Arc::new(CountingLauncher {
            fake: fake.clone(),
            launches: launches.clone(),
            captured: captured_mcp.clone(),
        }),
    )
    .unwrap();
    engine.recover().await.unwrap();

    let authority_bytes = Authority::generate().to_bytes();
    let authority = Authority::from_bytes(&authority_bytes).unwrap();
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
        identify.clone(),
    ));

    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr = mcp_listener.local_addr().unwrap();
    tokio::spawn(listener::serve_mcp(mcp_listener, server.clone()));

    // 1. Explicit external revocation while a session is alive must NOT regain authority on rotation.
    server.attach_mcp_bridge_with_ttl(mcp_addr, nix3code_bin(), Duration::from_secs(2));
    let dom_oss = server
        .engine
        .set_domain(None, "oss", &[proj.to_string_lossy().into_owned()], &[])
        .unwrap();
    let dom_work = server
        .engine
        .set_domain(
            None,
            "work",
            &[other_dir.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let pid = server.engine.add_project(&proj, "repo").unwrap();
    let acc = server
        .engine
        .add_account_for("claude", "personal", None)
        .unwrap();
    server.engine.assign_account(&acc, Some(&dom_oss)).unwrap();
    let tid_rev = server
        .engine
        .create_thread(&pid, &acc, "Revoked live run", "haiku")
        .unwrap();

    fake.script(vec![Step::Text("alive".into())]);
    server.engine.send(&tid_rev, "start").await.unwrap();
    let creds_path = PathBuf::from(
        captured_mcp.lock().unwrap()[0]
            .env
            .iter()
            .find(|(k, _)| k == nc_server::mcp::BRIDGE_CREDS_ENV)
            .unwrap()
            .1
            .clone(),
    );
    let creds_before: nc_server::mcp::BridgeCreds =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    let rev_id = nc_trust::revocation_ids(&creds_before.token, server.authority.public())
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    server.revoke_agent_run(&rev_id);

    // Wait past the 1s rotation interval: credentials must NOT be replaced with a fresh token.
    tokio::time::sleep(Duration::from_millis(1400)).await;
    let creds_after: nc_server::mcp::BridgeCreds =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(
        creds_after.token, creds_before.token,
        "explicitly revoked session must never mint a replacement grant"
    );
    let rev_key = FileKey::from_bytes(&hex::decode(&creds_after.key_hex).unwrap()).unwrap();
    let (st, body) = post_mcp(
        mcp_addr,
        &rev_key,
        &creds_after.token,
        &tid_rev,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(body["raw"].as_str().unwrap_or_default().contains("revoked"));

    // 2. Moving BOTH the login and project into a new matching domain while the 24h grant is
    // still fresh must immediately invalidate the old provider session on the next turn.
    server.attach_mcp_bridge(mcp_addr, nix3code_bin());
    let tid_move = server
        .engine
        .create_thread(&pid, &acc, "Moved domain thread", "haiku")
        .unwrap();
    let launches_before = launches.load(Ordering::SeqCst);
    fake.script(vec![Step::Text("turn 1".into())]);
    server.engine.send(&tid_move, "first").await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server
        .engine
        .thread(&tid_move)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(launches.load(Ordering::SeqCst), launches_before + 1);
    let old_creds_path = PathBuf::from(
        captured_mcp.lock().unwrap()[0]
            .env
            .iter()
            .find(|(k, _)| k == nc_server::mcp::BRIDGE_CREDS_ENV)
            .unwrap()
            .1
            .clone(),
    );
    let old_creds: nc_server::mcp::BridgeCreds =
        serde_json::from_slice(&std::fs::read(&old_creds_path).unwrap()).unwrap();

    // Move BOTH project root and account into `dom_work` (both match, so same_domain still passes).
    server
        .engine
        .set_domain(
            Some(&dom_oss),
            "oss",
            &[spare_dir.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    server
        .engine
        .set_domain(
            Some(&dom_work),
            "work",
            &[proj.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    server.engine.assign_account(&acc, Some(&dom_work)).unwrap();

    // IMMEDIATELY (before any new turn or renewal): the live session's old grant must already
    // be refused at request authorization because it was pinned to `dom_oss`, not `dom_work`.
    let old_key = FileKey::from_bytes(&hex::decode(&old_creds.key_hex).unwrap()).unwrap();
    let (st_mid, body_mid) = post_mcp(
        mcp_addr,
        &old_key,
        &old_creds.token,
        &tid_move,
        json!({ "jsonrpc": "2.0", "id": 20, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st_mid, StatusCode::UNAUTHORIZED);
    assert!(
        body_mid["raw"]
            .as_str()
            .unwrap_or_default()
            .contains("revoked"),
        "live grant pinned to old domain must be rejected immediately on request"
    );

    fake.script(vec![Step::Text("turn 2".into())]);
    server
        .engine
        .send(&tid_move, "second in new domain")
        .await
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while server
        .engine
        .thread(&tid_move)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < deadline2);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        launches.load(Ordering::SeqCst),
        launches_before + 2,
        "provider session must restart immediately when thread domain changes"
    );
    let (st_old, _) = post_mcp(
        mcp_addr,
        &old_key,
        &old_creds.token,
        &tid_move,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st_old, StatusCode::UNAUTHORIZED);

    // 3. Server restart with the SAME persistent root authority must reject copied tokens
    // minted before the restart (even if still unexpired).
    let copied_grant = server
        .mint_agent_run(&tid_move, Duration::from_secs(3600))
        .unwrap();
    let (st_pre, _) = post_mcp(
        mcp_addr,
        &copied_grant.key,
        &copied_grant.token,
        &tid_move,
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st_pre, StatusCode::OK);

    server.engine.shutdown().await;

    let engine2 = Engine::open(
        Config {
            home: home.clone(),
            claude: "/nix/store/fake/bin/claude".into(),
            git: nc_server::testkit::git(),
            env: vec![],
            permission_mode: "default".into(),
            interrupt_grace: Duration::from_millis(200),
        },
        Arc::new(CountingLauncher {
            fake: fake.clone(),
            launches: launches.clone(),
            captured: captured_mcp.clone(),
        }),
    )
    .unwrap();
    engine2.recover().await.unwrap();
    let authority2 = Authority::from_bytes(&authority_bytes).unwrap();
    let verifier2 = Verifier::new(authority2.public(), unix_now() - 5);
    let server2 = Arc::new(Server::new(
        engine2,
        authority2,
        verifier2,
        OWNER.into(),
        identify,
    ));
    let mcp_listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mcp_addr2 = mcp_listener2.local_addr().unwrap();
    tokio::spawn(listener::serve_mcp(mcp_listener2, server2.clone()));

    let (st_post, body_post) = post_mcp(
        mcp_addr2,
        &copied_grant.key,
        &copied_grant.token,
        &tid_move,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(st_post, StatusCode::UNAUTHORIZED);
    assert!(
        body_post["raw"]
            .as_str()
            .unwrap_or_default()
            .contains("revoked"),
        "copied prior-process token must be rejected as revoked after server restart"
    );

    server2.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_run_dir_rotation_visible_under_real_os_confinement_and_isolates_siblings() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = std::env::temp_dir().join(format!(
        "nc-mcp-confine-rot-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let home = dir.join("home");
    let repo = dir.join("repo");
    let account = home.join("accounts/own");
    let run_own = home.join("mcp-runs/run-own");
    let run_other = home.join("mcp-runs/run-other");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&account).unwrap();
    std::fs::create_dir_all(&run_own).unwrap();
    std::fs::create_dir_all(&run_other).unwrap();
    std::fs::write(home.join("root.key"), "secret-root").unwrap();
    std::fs::write(run_own.join("creds.json"), "v1").unwrap();
    std::fs::write(run_other.join("creds.json"), "sibling-secret").unwrap();

    let (mut policy, _) = nc_server::confinement::build_session_policy(
        &home,
        "p1",
        &repo,
        &repo,
        &[],
        &account,
        &[],
        None,
    );
    policy.read_only.push(run_own.clone());

    if let Err(reason) = policy.probe() {
        // Skip cleanly if running inside a nested sandbox that forbids Seatbelt/bwrap.
        eprintln!("skipping real OS confinement rotation check: {reason}");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let script = format!(
        "set -u\n\
         cat '{}'; echo\n\
         if cat '{}' 2>/dev/null; then echo LEAK_SIBLING; else echo BLOCKED_SIBLING; fi\n\
         if touch '{}' 2>/dev/null; then echo WRITE_ALLOWED; else echo WRITE_DENIED; fi\n\
         read _go\n\
         cat '{}'; echo\n",
        run_own.join("creds.json").display(),
        run_other.join("creds.json").display(),
        run_own.join("tamper").display(),
        run_own.join("creds.json").display(),
    );
    let mut cmd = policy
        .command(
            std::path::Path::new("/bin/sh"),
            &[
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from(script),
            ],
        )
        .unwrap();
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();

    assert_eq!(stdout.next_line().await.unwrap().unwrap(), "v1");
    assert_eq!(
        stdout.next_line().await.unwrap().unwrap(),
        "BLOCKED_SIBLING"
    );
    assert_eq!(stdout.next_line().await.unwrap().unwrap(), "WRITE_DENIED");

    // Atomically rotate creds.json from outside the exposed per-run directory.
    let tmp = home.join("mcp-runs/run-own.tmp");
    std::fs::write(&tmp, "v2").unwrap();
    std::fs::rename(&tmp, run_own.join("creds.json")).unwrap();

    stdin.write_all(b"go\n").await.unwrap();
    drop(stdin);
    assert_eq!(stdout.next_line().await.unwrap().unwrap(), "v2");
    assert!(child.wait().await.unwrap().success());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_bridge_dispatches_concurrent_requests_without_hol_blocking_and_preserves_error_ids() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let w = world("concurrent-bridge").await;
    let proj = w.dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = w.server.engine.add_project(&proj, "repo").unwrap();
    let acc = w
        .server
        .engine
        .add_account_for("claude", "personal", None)
        .unwrap();
    let tid = w
        .server
        .engine
        .create_thread(&pid, &acc, "Concurrent bridge thread", "haiku")
        .unwrap();

    // Hold a turn open so `request_secret` stays pending while a second call runs on the bridge.
    w.fake.script(vec![Step::Hang("waiting".into())]);
    w.server.engine.send(&tid, "hold turn").await.unwrap();

    let grant = w
        .server
        .mint_agent_run(&tid, Duration::from_secs(60))
        .unwrap();
    let creds_path = w.dir.join("concurrent-bridge-creds.json");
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

    // 1. Send a blocking `request_secret` as id=101, then immediately send `thread_set_title` as id=102.
    let secret_req = json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "tools/call",
        "params": {
            "name": "request_secret",
            "arguments": {
                "name": "API_KEY",
                "prompt": "Enter key",
                "timeout_secs": 30
            }
        }
    });
    let fast_req = json!({
        "jsonrpc": "2.0",
        "id": 102,
        "method": "tools/call",
        "params": {
            "name": "thread_set_title",
            "arguments": { "title": "Completed while secret pending" }
        }
    });
    stdin
        .write_all(format!("{secret_req}\n{fast_req}\n").as_bytes())
        .await
        .unwrap();

    // 2. id=102 MUST arrive before id=101 is answered (proving no head-of-line blocking).
    let first_reply: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_reply["id"], 102);
    assert_eq!(first_reply["result"]["isError"], false);
    assert_eq!(
        w.server.engine.thread(&tid).unwrap().unwrap().thread.title,
        "Completed while secret pending"
    );

    // 3. Now resolve the pending `request_secret` and verify id=101 returns the secret cleanly.
    let req_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let detail = w.server.engine.thread(&tid).unwrap().unwrap();
            if let Some(r) = detail
                .requests
                .iter()
                .find(|r| r.tool_name == "RequestSecret")
            {
                break r.id.clone();
            }
            assert!(Instant::now() < deadline, "secret request did not open");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    w.server
        .engine
        .respond_with(
            &tid,
            &req_id,
            true,
            Some(json!({ "secret": "s3cr3t-value" })),
            None,
            false,
        )
        .await
        .unwrap();

    let second_reply: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(second_reply["id"], 101);
    assert_eq!(second_reply["result"]["isError"], false);
    assert_eq!(
        second_reply["result"]["structuredContent"]["secret"],
        "s3cr3t-value"
    );

    // 4. Revoke the grant: unauthorized notifications must produce NO reply, while requests
    // must receive a matching-id 401 error.
    w.server.revoke_agent_run(&grant.revocation_id);
    let denied_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
        "params": {}
    });
    let denied_req = json!({
        "jsonrpc": "2.0",
        "id": "err-id-401",
        "method": "tools/list",
        "params": {}
    });
    stdin
        .write_all(format!("{denied_notif}\n{denied_req}\n").as_bytes())
        .await
        .unwrap();
    let err_reply: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(err_reply["id"], "err-id-401");
    assert!(
        err_reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("401")
    );

    drop(stdin);
    assert!(child.wait().await.unwrap().success());
    w.server.engine.shutdown().await;
}

#[tokio::test]
async fn mcp_review_cancel_suppresses_active_turn_return_notice_and_enforces_requester_ownership() {
    let w = world("review-cancel").await;
    let e = &w.server.engine;
    let proj = w.dir.join("repo");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = e.add_project(&proj, "repo").unwrap();
    let acc = e.add_account_for("claude", "personal", None).unwrap();

    let primary = e.create_thread(&pid, &acc, "Primary", "haiku").unwrap();
    let bystander = e.create_thread(&pid, &acc, "Bystander", "haiku").unwrap();
    let reviewer = e
        .create_thread_with_mode(&pid, &acc, "Reviewer", "haiku", &[], None, Some("plan"))
        .unwrap();

    let primary_grant = w
        .server
        .mint_agent_run(&primary, Duration::from_secs(60))
        .unwrap();
    let bystander_grant = w
        .server
        .mint_agent_run(&bystander, Duration::from_secs(60))
        .unwrap();

    // Pause the reviewer's turn on an approval so we can cancel the return notice AFTER the turn starts.
    w.fake.script(vec![
        Step::Tool {
            name: "Read".into(),
            input: json!({}),
        },
        Step::Text("review completed without return notice".into()),
    ]);

    let (st, res) = post_mcp(
        w.addr,
        &primary_grant.key,
        &primary_grant.token,
        &primary,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "thread_send",
                "arguments": {
                    "thread_id": reviewer,
                    "message": "please review this",
                    "mode": "queue",
                    "client_request_id": "rc-1",
                    "notify_on_completion": true
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let receipt_id = res["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until the reviewer's turn has started and reached the approval gate.
    let approval_req_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let detail = e.thread(&reviewer).unwrap().unwrap();
            if detail.thread.active_turn_id.is_some()
                && let Some(req) = detail.requests.first()
            {
                break req.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "reviewer turn did not reach gate"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    assert_eq!(e.shell().unwrap().reviews.len(), 1);

    // 1. A bystander thread in the same domain cannot cancel primary's review notice.
    let (_, bad_cancel) = post_mcp(
        w.addr,
        &bystander_grant.key,
        &bystander_grant.token,
        &bystander,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "review_cancel",
                "arguments": { "thread_id": reviewer, "receipt_id": receipt_id }
            }
        }),
    )
    .await;
    assert_eq!(bad_cancel["result"]["isError"], true);
    assert_eq!(e.shell().unwrap().reviews.len(), 1);

    // 2. Primary cancels the return notice while the reviewer's turn is running.
    let (_, ok_cancel) = post_mcp(
        w.addr,
        &primary_grant.key,
        &primary_grant.token,
        &primary,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "review_cancel",
                "arguments": { "thread_id": reviewer, "receipt_id": receipt_id }
            }
        }),
    )
    .await;
    assert_eq!(ok_cancel["result"]["isError"], false);
    assert_eq!(ok_cancel["result"]["structuredContent"]["cancelled"], true);
    assert!(e.shell().unwrap().reviews.is_empty());

    // 3. Re-cancelling is idempotent (`cancelled: false`).
    let (_, again) = post_mcp(
        w.addr,
        &primary_grant.key,
        &primary_grant.token,
        &primary,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "review_cancel",
                "arguments": { "thread_id": reviewer, "receipt_id": receipt_id }
            }
        }),
    )
    .await;
    assert_eq!(again["result"]["structuredContent"]["cancelled"], false);

    // 4. Approve the reviewer's pending gate so its turn finishes cleanly without being interrupted.
    e.respond(&reviewer, &approval_req_id, true).await.unwrap();
    let finish_deadline = Instant::now() + Duration::from_secs(5);
    while e
        .thread(&reviewer)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
    {
        assert!(Instant::now() < finish_deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reviewer completed its turn, and primary received NO return notice or queued turn.
    let rev_detail = e.thread(&reviewer).unwrap().unwrap();
    assert_eq!(rev_detail.turns.len(), 1);
    assert_eq!(
        rev_detail.turns[0].status,
        nc_protocol::TurnStatus::Completed
    );
    let pri_detail = e.thread(&primary).unwrap().unwrap();
    assert!(pri_detail.turns.is_empty());
    assert!(pri_detail.queued.is_empty());

    // 5. Retrying the original request still deduplicates cleanly (receipt preserved).
    let (_, retry) = post_mcp(
        w.addr,
        &primary_grant.key,
        &primary_grant.token,
        &primary,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "thread_send",
                "arguments": {
                    "thread_id": reviewer,
                    "message": "please review this",
                    "mode": "queue",
                    "client_request_id": "rc-1",
                    "notify_on_completion": true
                }
            }
        }),
    )
    .await;
    assert_eq!(retry["result"]["structuredContent"]["deduplicated"], true);
    assert_eq!(retry["result"]["structuredContent"]["id"], receipt_id);

    e.shutdown().await;
}

/// Exercise the actual reader while it is still ahead of the pinned channel.
/// Only the temporary run records and admission receipt are fixtures.
#[tokio::test]
#[ignore = "set NC_RUN_READER to a Provable binary with show run"]
async fn inspect_run_through_authenticated_mcp() {
    let w = world("inspect").await;
    let e = &w.server.engine;
    e.set_provable(std::env::var_os("NC_RUN_READER").unwrap().into());
    let repo = w.dir.join("project");
    let run = repo.join(".provable/runs/check-1");
    std::fs::create_dir_all(run.join("steps")).unwrap();
    let write =
        |file: &str, record: Value| std::fs::write(run.join(file), record.to_string()).unwrap();
    write(
        "began.json",
        json!({"schema":"provable.attempt.v2","kind":"run","name":"check-1","of":"admit",
        "pid":42,"began":"2026-12-26T00:00:00Z","attempt":{"target":"main","name":"trial"}}),
    );
    write(
        "ended.json",
        json!({"schema":"provable.attempt_end.v2","ended":"2026-12-26T00:01:00Z","said":"","came":"reported"}),
    );
    write(
        "steps/01_compile.json",
        json!({"schema":"provable.step.v1","run":"check-1","step":"compile",
        "position":1,"attempt":1,"kind":"build","acts_as":"nobody","state":"Failed",
        "cause":{"code":"tests_failed","summary":"private detail"},"output":{"scheduled":{"waited_seconds":2.5},
        "machine_activity":{"processors":16,"step_seconds":4,"covered_seconds":2,"cpu_seconds":{
            "step":1,"rest_of_run":0.5,"outside_run":4.5,"extra":"private detail"}}}}),
    );
    let project = e.add_project(&repo, "project").unwrap();
    let account = e.add_account("test").unwrap();
    let owner = e
        .create_thread(&project, &account, "owner", "haiku")
        .unwrap();
    let job = nc_store::Admission {
        id: "trial".into(),
        project,
        cwd: repo.to_string_lossy().into_owned(),
        target: "main".into(),
        rev: "a".repeat(40),
        owner: owner.clone(),
        started: 1,
        state: "starting".into(),
        result: None,
    };
    let mut db = nc_store::Store::open(&w.dir.join("home/state.sqlite")).unwrap();
    db.claim_admission(&job, "request").unwrap();
    db.finish_admission(
        "trial",
        &json!({"runs":["check-1"],"came":"refused"}),
        2,
        vec![],
    )
    .unwrap();
    let grant = w
        .server
        .mint_agent_run(&owner, Duration::from_secs(60))
        .unwrap();
    let (status, reply) = post_mcp(w.addr,&grant.key,&grant.token,&owner,
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"provable_admission_status",
            "arguments":{"client_request_id":"request","run":"check-1"}}})).await;
    assert_eq!(status, StatusCode::OK);
    let result = &reply["result"]["structuredContent"];
    assert_eq!(
        result["inspection"]["steps"][0]["cause"], "tests_failed",
        "{reply}"
    );
    assert_eq!(result["inspection"]["steps"][0]["waited_seconds"], 2.5);
    let activity = &result["inspection"]["steps"][0]["machine_activity"];
    assert_eq!(activity["covered_seconds"], 2.);
    assert_eq!(activity["step_seconds"], 4.);
    assert_eq!(activity["cpu_seconds"]["outside_run"], 4.5);
    assert_eq!(activity["processors"], 16);
    assert_eq!(result["result"]["came"], "refused");
    assert!(!reply.to_string().contains("private detail"));
}

/// Run via spikes/observation/schedule --inspect. Only the watcher receipt is
/// seeded. Recover the decision and run links from the real attempt.
#[tokio::test]
#[ignore = "requires disposable Barz admission records"]
async fn inspect_barz_admission() {
    let w = world("barz-inspect").await;
    let e = &w.server.engine;
    let env = |k| std::env::var(k).unwrap();
    e.set_provable(env("NC_RUN_READER").into());
    let cwd = env("NC_TRIAL_PROJECT");
    let id = env("NC_TRIAL_ATTEMPT");
    let project = e.add_project(std::path::Path::new(&cwd), "Barz").unwrap();
    let account = e.add_account("test").unwrap();
    let owner = e
        .create_thread(&project, &account, "owner", "haiku")
        .unwrap();
    let job = nc_store::Admission {
        id: id.clone(),
        project,
        cwd,
        target: "trial".into(),
        rev: env("NC_TRIAL_REV"),
        owner: owner.clone(),
        started: 1,
        state: "starting".into(),
        result: None,
    };
    nc_store::Store::open(&w.dir.join("home/state.sqlite"))
        .unwrap()
        .claim_admission(&job, "request")
        .unwrap();
    e.recover().await.unwrap();
    let grant = w
        .server
        .mint_agent_run(&owner, Duration::from_secs(60))
        .unwrap();
    let ask = async |arguments: Value| {
        let (status, reply) = post_mcp(w.addr,&grant.key,&grant.token,&owner,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"provable_admission_status","arguments":arguments}})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    };
    let receipt = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let reply = ask(json!({"client_request_id":"request"})).await;
            if !reply["result"].is_null() {
                break reply;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let run = receipt["result"]["runs"][0].as_str().unwrap();
    let reply = ask(json!({"task_id":id,"run":run})).await;
    println!("{}", reply["inspection"]);
    let steps = reply["inspection"]["steps"].as_array().unwrap();
    let step = |name: &str| steps.iter().find(|s| s["step"] == name).unwrap();
    let state = |name: &str| step(name)["state"].as_str().unwrap();
    assert_eq!(step("score-think")["supervision"]["gone"], true);
    let activity = &step("score-think")["machine_activity"];
    assert!(activity["step_seconds"].as_f64().unwrap() >= 3.);
    assert!(activity["covered_seconds"].as_f64().unwrap() > 0.);
    assert!(!reply.to_string().contains("other_programs"));
    let expected = if id == "broken" {
        assert_eq!(step("score-think")["cause"], "check_failed");
        assert_eq!(step("report")["cause"], "producer_not_passed");
        assert_eq!(step("report")["producer"], "score-think");
        ["Succeeded", "Failed", "NotStarted"]
    } else {
        assert_eq!(step("score-plain")["reused_from_run"], env("NC_PRIOR_RUN"));
        assert!(step("score-plain").get("tree_usage").is_none());
        assert!(step("score-plain").get("machine_activity").is_none());
        assert_eq!(
            step("report")["inputs"],
            json!(["score-plain", "score-think"])
        );
        ["Reused", "Succeeded", "Succeeded"]
    };
    assert_eq!(
        ["score-plain", "score-think", "report"].map(state),
        expected
    );
    assert_eq!(
        receipt["result"]["came"],
        if id == "broken" {
            "checks_failed"
        } else {
            "admitted"
        }
    );
}

#[tokio::test]
async fn mcp_usage_summary_is_domain_scoped_and_aggregates_turn_costs() {
    let w = world("usage-summary").await;
    let e = &w.server.engine;
    let oss_dir = w.dir.join("oss-repo");
    let work_dir = w.dir.join("work-repo");
    std::fs::create_dir_all(&oss_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let dom_oss = e
        .set_domain(None, "oss", &[oss_dir.to_string_lossy().into_owned()], &[])
        .unwrap();
    let dom_work = e
        .set_domain(
            None,
            "work",
            &[work_dir.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();
    let p_oss = e.add_project(&oss_dir, "oss-repo").unwrap();
    let p_work = e.add_project(&work_dir, "work-repo").unwrap();
    let a_oss = e
        .add_account_for("claude", "OSS Claude", Some(&dom_oss))
        .unwrap();
    let a_work = e
        .add_account_for("claude", "Work Claude", Some(&dom_work))
        .unwrap();

    let t_oss = e
        .create_thread(&p_oss, &a_oss, "OSS thread", "haiku")
        .unwrap();
    let t_work = e
        .create_thread(&p_work, &a_work, "Work thread", "haiku")
        .unwrap();

    w.fake.script(vec![Step::Text("oss done".into())]);
    e.send(&t_oss, "run oss").await.unwrap();
    w.fake.script(vec![Step::Text("work done".into())]);
    e.send(&t_work, "run work").await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while e
        .thread(&t_oss)
        .unwrap()
        .unwrap()
        .thread
        .active_turn_id
        .is_some()
        || e.thread(&t_work)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let oss_grant = w
        .server
        .mint_agent_run(&t_oss, Duration::from_secs(60))
        .unwrap();
    let (st, reply) = post_mcp(
        w.addr,
        &oss_grant.key,
        &oss_grant.token,
        &t_oss,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "usage_summary",
                "arguments": { "window_hours": 24 }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(reply["result"]["isError"], false);
    let scoped = &reply["result"]["structuredContent"];
    assert_eq!(scoped["total_turns"], 1);
    assert_eq!(scoped["completed_turns"], 1);
    let scoped_projects = scoped["by_project"].as_array().unwrap();
    assert_eq!(scoped_projects.len(), 1);
    assert_eq!(scoped_projects[0]["project_name"], "oss-repo");

    // Owner-level summary sees both domains, and out-of-range windows are rejected consistently.
    let owner = e.usage_summary(None, Some(24)).unwrap();
    assert_eq!(owner.total_turns, 2);
    assert_eq!(owner.by_project.len(), 2);
    assert!(e.usage_summary(None, Some(0)).is_err());
    assert!(e.usage_summary(None, Some(10000)).is_err());

    for bad_hours in [0, 10000] {
        let (_, bad) = post_mcp(
            w.addr,
            &oss_grant.key,
            &oss_grant.token,
            &t_oss,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "usage_summary",
                    "arguments": { "window_hours": bad_hours }
                }
            }),
        )
        .await;
        assert_eq!(bad["result"]["isError"], true);
    }

    // Cross-domain review_cancel must fail with the same domain error whether or not a pending
    // review exists (no cross-domain existence oracle).
    let (_, xdom) = post_mcp(
        w.addr,
        &oss_grant.key,
        &oss_grant.token,
        &t_oss,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "review_cancel",
                "arguments": { "thread_id": t_work, "receipt_id": "nonexistent-receipt" }
            }
        }),
    )
    .await;
    assert_eq!(xdom["result"]["isError"], true);
    assert!(
        xdom["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("another authorization domain")
    );

    // Passing a stale pinned domain (simulating a concurrent domain move between auth and
    // store lock acquisition) must be rejected atomically for usage, review_cancel, and task_cancel.
    assert!(
        e.usage_summary_for_agent(&t_oss, Some(&dom_work), None, Some(24))
            .unwrap_err()
            .to_string()
            .contains("domain changed")
    );
    assert!(
        e.cancel_review(Some((&t_oss, Some(&dom_work))), &t_oss, "any")
            .unwrap_err()
            .to_string()
            .contains("domain changed")
    );
    assert!(
        e.cancel_child_task(&t_oss, Some(Some(&dom_work)), &t_oss)
            .await
            .unwrap_err()
            .to_string()
            .contains("domain changed")
    );

    e.shutdown().await;
}

#[tokio::test]
async fn mcp_scheduled_tasks_lifecycle_isolation_domain_change_and_hop_caps() {
    let w = world("mcp-schedules").await;
    let fake = &w.fake;
    let e = &w.server.engine;

    let oss_dir = w.dir.join("oss-repo");
    let work_dir = w.dir.join("work-repo");
    std::fs::create_dir_all(&oss_dir).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    let dom_oss = e
        .set_domain(None, "oss", &[oss_dir.to_string_lossy().into_owned()], &[])
        .unwrap();
    let dom_work = e
        .set_domain(
            None,
            "work",
            &[work_dir.to_string_lossy().into_owned()],
            &[],
        )
        .unwrap();

    let p_oss = e.add_project(&oss_dir, "oss-repo").unwrap();
    let a_oss = e.add_account("OSS").unwrap();
    e.assign_account(&a_oss, Some(&dom_oss)).unwrap();

    let t1 = e
        .create_thread(&p_oss, &a_oss, "Worker 1", "haiku")
        .unwrap();
    let t2 = e
        .create_thread(&p_oss, &a_oss, "Worker 2", "haiku")
        .unwrap();

    let g1 = w
        .server
        .mint_agent_run(&t1, Duration::from_secs(60))
        .unwrap();
    let g2 = w
        .server
        .mint_agent_run(&t2, Duration::from_secs(60))
        .unwrap();

    // 1. Input validation failures.
    for bad_args in [
        json!({ "prompt": "   ", "delay_secs": 30 }),
        json!({ "prompt": "missing timing" }),
        json!({ "prompt": "both timings", "delay_secs": 30, "interval_secs": 60 }),
        json!({ "prompt": "too fast recurring", "interval_secs": 5 }),
        json!({ "prompt": "max_runs on oneshot", "delay_secs": 30, "max_runs": 2 }),
        json!({ "prompt": "zero max_runs", "interval_secs": 60, "max_runs": 0 }),
    ] {
        let (st, res) = post_mcp(
            w.addr,
            &g1.key,
            &g1.token,
            &t1,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "schedule_task", "arguments": bad_args }
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res["result"]["isError"], true);
    }

    // 2. Create one-shot with idempotency + mismatch check.
    let (st, created) = post_mcp(
        w.addr,
        &g1.key,
        &g1.token,
        &t1,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": {
                    "prompt": "Check build status",
                    "delay_secs": 600,
                    "client_request_id": "oneshot-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(created["result"]["isError"], false);
    assert_eq!(
        created["result"]["structuredContent"]["deduplicated"],
        false
    );
    let oneshot_id = created["result"]["structuredContent"]["schedule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let oneshot_due = created["result"]["structuredContent"]["schedule"]["next_fire_at"]
        .as_i64()
        .unwrap();

    let (_, replay) = post_mcp(
        w.addr,
        &g1.key,
        &g1.token,
        &t1,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": {
                    "prompt": "Check build status",
                    "delay_secs": 600,
                    "client_request_id": "oneshot-1"
                }
            }
        }),
    )
    .await;
    assert_eq!(replay["result"]["isError"], false);
    assert_eq!(replay["result"]["structuredContent"]["deduplicated"], true);
    assert_eq!(
        replay["result"]["structuredContent"]["schedule"]["id"],
        oneshot_id
    );

    // 3. Create recurring schedule (max_runs = 2) on t1.
    let (_, rec) = post_mcp(
        w.addr,
        &g1.key,
        &g1.token,
        &t1,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": {
                    "prompt": "Recurring check",
                    "interval_secs": 300,
                    "max_runs": 2
                }
            }
        }),
    )
    .await;
    assert_eq!(rec["result"]["isError"], false);
    let rec_id = rec["result"]["structuredContent"]["schedule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 4. Thread isolation: t2 cannot see or cancel t1's schedules (no existence oracle).
    let (_, t2_list) = post_mcp(
        w.addr,
        &g2.key,
        &g2.token,
        &t2,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "schedule_list", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(t2_list["result"]["isError"], false);
    assert_eq!(
        t2_list["result"]["structuredContent"]["schedules"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let (_, t2_cancel) = post_mcp(
        w.addr,
        &g2.key,
        &g2.token,
        &t2,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "schedule_cancel", "arguments": { "schedule_id": oneshot_id } }
        }),
    )
    .await;
    assert_eq!(t2_cancel["result"]["isError"], false);
    assert_eq!(t2_cancel["result"]["structuredContent"]["cancelled"], false);

    // 5. Stale pinned domain fails closed on create/list/cancel.
    assert!(
        e.list_schedules_for_agent(&t1, Some(&dom_work), true)
            .unwrap_err()
            .to_string()
            .contains("domain changed")
    );
    assert!(
        e.cancel_schedule_for_agent(&t1, Some(&dom_work), &oneshot_id)
            .unwrap_err()
            .to_string()
            .contains("domain changed")
    );

    // 6. Fire both schedules deterministically and confirm delivery + recurring advance.
    fake.script(vec![Step::Text("Tick 1 done".into())]);
    fake.script(vec![Step::Text("Tick 2 done".into())]);
    let fire_at = oneshot_due + 5_000;
    let fired = e.fire_due_schedules(fire_at).unwrap();
    assert_eq!(fired, 2);

    // Wait for both scheduled turns to run and complete on t1.
    let deadline = Instant::now() + Duration::from_secs(5);
    let detail = loop {
        let d = e.thread(&t1).unwrap().unwrap();
        if d.turns.len() >= 2 && d.thread.active_turn_id.is_none() && d.queued.is_empty() {
            break d;
        }
        assert!(Instant::now() < deadline, "scheduled turns did not finish");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(
        detail.turns[0].sender,
        Some(nc_protocol::Sender::Agent {
            thread_id: t1.clone(),
            title: "Scheduled task".into(),
        })
    );
    let all_t1 = e.list_schedules(Some(&t1), true).unwrap();
    let one_row = all_t1.iter().find(|s| s.id == oneshot_id).unwrap();
    assert_eq!(one_row.cancel_reason.as_deref(), Some("completed"));
    let rec_row = all_t1.iter().find(|s| s.id == rec_id).unwrap();
    assert_eq!(rec_row.runs, 1);
    assert_eq!(rec_row.cancelled_at, None);
    assert_eq!(rec_row.next_fire_at, fire_at + 300_000);

    // 7. Second tick completes the recurring schedule (`max_runs = 2`).
    fake.script(vec![Step::Text("Tick 3 done".into())]);
    assert_eq!(e.fire_due_schedules(rec_row.next_fire_at + 1).unwrap(), 1);
    let rec_done = e
        .list_schedules(Some(&t1), true)
        .unwrap()
        .into_iter()
        .find(|s| s.id == rec_id)
        .unwrap();
    assert_eq!(rec_done.runs, 2);
    assert_eq!(rec_done.cancel_reason.as_deref(), Some("completed"));

    // 8. Domain change auto-cancels an active schedule instead of firing it.
    let (_, dom_sched) = post_mcp(
        w.addr,
        &g1.key,
        &g1.token,
        &t1,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": { "prompt": "Should cancel on domain move", "delay_secs": 600 }
            }
        }),
    )
    .await;
    let dom_sched_id = dom_sched["result"]["structuredContent"]["schedule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let dom_sched_due = dom_sched["result"]["structuredContent"]["schedule"]["next_fire_at"]
        .as_i64()
        .unwrap();
    // Reassign account to dom_work -> thread t1 is no longer in dom_oss.
    e.assign_account(&a_oss, Some(&dom_work)).unwrap();
    assert_eq!(e.fire_due_schedules(dom_sched_due + 1000).unwrap(), 0);
    let cancelled_row = e
        .list_schedules(Some(&t1), true)
        .unwrap()
        .into_iter()
        .find(|s| s.id == dom_sched_id)
        .unwrap();
    assert_eq!(
        cancelled_row.cancel_reason.as_deref(),
        Some("domain_changed")
    );
    // Restore domain for hop-cap + budget tests.
    e.assign_account(&a_oss, Some(&dom_oss)).unwrap();

    // 9a. Unlimited recurring schedule consumes one hop per autonomous firing and auto-cancels at
    // MAX_WAKEUP_HOPS (4) without an intervening human turn.
    let t_rec = e
        .create_thread(&p_oss, &a_oss, "Unlimited Recurring", "haiku")
        .unwrap();
    let (inf_sched, _) = e
        .create_schedule_for_agent(
            &t_rec,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "Poll forever",
                interval_secs: 60,
                recurring: true,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    let mut next_tick = inf_sched.next_fire_at + 100;
    for expected_run in 1..=4 {
        fake.script(vec![Step::Text(format!("poll-{expected_run}"))]);
        assert_eq!(e.fire_due_schedules(next_tick).unwrap(), 1);
        let row = e
            .list_schedules(Some(&t_rec), true)
            .unwrap()
            .into_iter()
            .find(|s| s.id == inf_sched.id)
            .unwrap();
        assert_eq!(row.runs, expected_run);
        assert_eq!(row.cancelled_at, None);
        next_tick = row.next_fire_at + 100;
    }
    // 5th autonomous tick hits MAX_WAKEUP_HOPS and auto-cancels.
    assert_eq!(e.fire_due_schedules(next_tick).unwrap(), 0);
    let stopped_rec = e
        .list_schedules(Some(&t_rec), true)
        .unwrap()
        .into_iter()
        .find(|s| s.id == inf_sched.id)
        .unwrap();
    assert_eq!(stopped_rec.runs, 4);
    assert_eq!(
        stopped_rec.cancel_reason.as_deref(),
        Some("wakeup_hop_limit")
    );
    // Drain all 4 scheduled turns on t_rec so its 4 scripted replies cannot race later steps.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e.thread(&t_rec).unwrap().unwrap();
        if d.turns.len() == 4 && d.thread.active_turn_id.is_none() && d.queued.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "t_rec turns did not drain");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 9b. Wakeup budget saturation defers firing by 30s when hops are reset by human turns within
    // the same 5-minute window.
    let mut budget_now = {
        let (first, _) = e
            .create_schedule_for_agent(
                &t2,
                Some(&dom_oss),
                nc_server::engine::schedules::CreateScheduleRequest {
                    prompt: "budget-seed",
                    interval_secs: 600,
                    recurring: false,
                    max_runs: None,
                    client_request_id: None,
                },
            )
            .unwrap();
        first.next_fire_at + 5_000
    };
    // Run 4 waves of 4 schedules (16 total wakeups within 5m), resetting hops with a human turn
    // between waves so hop cap does not trigger before the rolling wakeup budget.
    for wave in 0..4 {
        let need = if wave == 0 { 3 } else { 4 };
        for i in 0..need {
            let _ = e
                .create_schedule_for_agent(
                    &t2,
                    Some(&dom_oss),
                    nc_server::engine::schedules::CreateScheduleRequest {
                        prompt: &format!("wave-{wave}-{i}"),
                        interval_secs: 600,
                        recurring: false,
                        max_runs: None,
                        client_request_id: None,
                    },
                )
                .unwrap();
        }
        assert_eq!(e.fire_due_schedules(budget_now).unwrap(), 4);
        // Clear queued items on t2 and run a human turn so hop resets to 0.
        for q in e.thread(&t2).unwrap().unwrap().queued {
            let _ = e.unqueue(&t2, &q.id);
        }
        let wait_idle = Instant::now() + Duration::from_secs(5);
        while e
            .thread(&t2)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
        {
            assert!(Instant::now() < wait_idle, "t2 active turn did not finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fake.script(vec![Step::Text(format!("human-reset-{wave}"))]);
        e.send(&t2, "human reset").await.unwrap();
        let wait_reset = Instant::now() + Duration::from_secs(5);
        while e
            .thread(&t2)
            .unwrap()
            .unwrap()
            .thread
            .active_turn_id
            .is_some()
        {
            assert!(Instant::now() < wait_reset, "human reset did not finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        budget_now += 100;
    }
    // 17th schedule within the same 5-minute window (at hop 0) must defer by 30s.
    let (deferred_task, _) = e
        .create_schedule_for_agent(
            &t2,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "Should defer",
                interval_secs: 10,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    let probe_at = deferred_task.next_fire_at.max(budget_now + 100);
    assert_eq!(e.fire_due_schedules(probe_at).unwrap(), 0);
    let after_defer = e
        .list_schedules(Some(&t2), false)
        .unwrap()
        .into_iter()
        .find(|s| s.id == deferred_task.id)
        .unwrap();
    assert!(
        after_defer.next_fire_at >= probe_at + 30_000,
        "expected budget deferral by 30s, got {}",
        after_defer.next_fire_at
    );
    assert!(e.cancel_schedule(&deferred_task.id).unwrap());

    // 10. Hop-cap refusal: a thread at hop 4 cannot create new schedules.
    let t_hop = e.create_thread(&p_oss, &a_oss, "Hop Cap", "haiku").unwrap();
    let g_hop = w
        .server
        .mint_agent_run(&t_hop, Duration::from_secs(60))
        .unwrap();
    // t1 is at hop 3 from its 3 scheduled ticks above, so one send to t_hop puts t_hop at hop 4.
    fake.script(vec![Step::Text("hop 4 ok".into())]);
    let (_, h4) = post_mcp(
        w.addr,
        &g1.key,
        &g1.token,
        &t1,
        json!({
            "jsonrpc": "2.0", "id": 22, "method": "tools/call",
            "params": { "name": "thread_send", "arguments": { "thread_id": t_hop, "message": "hop 4", "mode": "queue" } }
        }),
    )
    .await;
    assert_eq!(h4["result"]["isError"], false, "h4 failed: {h4}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e.thread(&t_hop).unwrap().unwrap();
        if d.turns.len() == 1 && d.thread.active_turn_id.is_none() && d.queued.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "t_hop turn did not drain");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (_, hop_refused) = post_mcp(
        w.addr,
        &g_hop.key,
        &g_hop.token,
        &t_hop,
        json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": { "prompt": "Blocked at hop 4", "delay_secs": 60 }
            }
        }),
    )
    .await;
    assert_eq!(hop_refused["result"]["isError"], true);
    assert!(
        hop_refused["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("wakeup limit")
    );

    // 11. Queued scheduled prompt revalidates its domain pin atomically at promotion: moving BOTH
    // the project root and account into another valid domain while the thread is busy drops the
    // scheduled prompt instead of running it under the new authority, and still advances the queue.
    let move_dir = w.dir.join("move-repo");
    std::fs::create_dir_all(&move_dir).unwrap();
    let p_move = e.add_project(&move_dir, "move-repo").unwrap();
    let a_move = e.add_account("Movable").unwrap();
    e.set_domain(
        Some(&dom_oss),
        "oss",
        &[
            oss_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e.assign_account(&a_move, Some(&dom_oss)).unwrap();
    let t_pin = e
        .create_thread(&p_move, &a_move, "Domain Move Queue", "haiku")
        .unwrap();

    // Start a held turn on t_pin so the scheduled prompt queues instead of promoting immediately.
    fake.script(vec![Step::Hang("holding".into())]);
    let hold_start = e.send(&t_pin, "initial busy turn").await.unwrap();
    assert!(!hold_start.is_empty());
    let (pinned_sched, _) = e
        .create_schedule_for_agent(
            &t_pin,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "STALE_OSS_SCHEDULED_PROMPT",
                interval_secs: 600,
                recurring: false,
                max_runs: None,
                client_request_id: Some("reassigned-req"),
            },
        )
        .unwrap();
    // Also create a second still-active dom_oss schedule to verify domain-scoped list/cancel
    // after t_pin moves into dom_work.
    let (active_oss_sched, _) = e
        .create_schedule_for_agent(
            &t_pin,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "SECRET_OSS_ACTIVE_PROMPT",
                interval_secs: 3600,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    assert_eq!(
        e.fire_due_schedules(pinned_sched.next_fire_at + 100)
            .unwrap(),
        1
    );
    // Queue a genuine human follow-up behind the scheduled prompt.
    e.send(&t_pin, "HUMAN_FOLLOWUP_IN_WORK").await.unwrap();
    assert_eq!(e.thread(&t_pin).unwrap().unwrap().queued.len(), 2);

    // Move BOTH move_dir and a_move together into dom_work before the active turn finishes.
    e.set_domain(
        Some(&dom_oss),
        "oss",
        &[oss_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e.set_domain(
        Some(&dom_work),
        "work",
        &[
            work_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e.assign_account(&a_move, Some(&dom_work)).unwrap();

    // Interrupt the held turn; only the human follow-up should run, never STALE_OSS_SCHEDULED_PROMPT.
    fake.script(vec![Step::Text("Human followup ran".into())]);
    e.interrupt(&t_pin).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let pin_detail = loop {
        let d = e.thread(&t_pin).unwrap().unwrap();
        if d.turns.len() >= 2 && d.thread.active_turn_id.is_none() && d.queued.is_empty() {
            break d;
        }
        assert!(Instant::now() < deadline, "t_pin queue did not drain");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(pin_detail.turns.len(), 2);
    let user_texts: Vec<&str> = pin_detail
        .items
        .iter()
        .filter(|i| i.kind == nc_protocol::ItemKind::UserText)
        .map(|i| i.text.as_str())
        .collect();
    assert!(
        !user_texts
            .iter()
            .any(|t| t.contains("STALE_OSS_SCHEDULED_PROMPT")),
        "stale scheduled prompt ran under new domain: {user_texts:?}"
    );
    assert!(
        user_texts
            .iter()
            .any(|t| t.contains("HUMAN_FOLLOWUP_IN_WORK")),
        "queued human follow-up did not advance after dropping stale schedule: {user_texts:?}"
    );

    // 11b. Domain-scoped agent schedule isolation after reassignment: t_pin (now in dom_work)
    // must NOT see historical dom_oss prompts, cancel dom_oss schedules, or collide with dom_oss
    // client_request_id values.
    let g_pin_work = w
        .server
        .mint_agent_run(&t_pin, Duration::from_secs(60))
        .unwrap();
    let (_, work_list) = post_mcp(
        w.addr,
        &g_pin_work.key,
        &g_pin_work.token,
        &t_pin,
        json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": { "name": "schedule_list", "arguments": { "include_inactive": true } }
        }),
    )
    .await;
    assert_eq!(work_list["result"]["isError"], false);
    assert!(
        work_list["result"]["structuredContent"]["schedules"]
            .as_array()
            .unwrap()
            .is_empty(),
        "prior-domain schedules leaked into dom_work list: {work_list}"
    );
    let (_, work_cancel_oss) = post_mcp(
        w.addr,
        &g_pin_work.key,
        &g_pin_work.token,
        &t_pin,
        json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": { "name": "schedule_cancel", "arguments": { "schedule_id": active_oss_sched.id } }
        }),
    )
    .await;
    assert_eq!(work_cancel_oss["result"]["isError"], false);
    assert_eq!(
        work_cancel_oss["result"]["structuredContent"]["cancelled"],
        false
    );
    // Reusing the same client_request_id in dom_work creates a brand-new schedule without colliding
    // with or exposing the dom_oss schedule.
    let (_, work_create_same_req) = post_mcp(
        w.addr,
        &g_pin_work.key,
        &g_pin_work.token,
        &t_pin,
        json!({
            "jsonrpc": "2.0",
            "id": 32,
            "method": "tools/call",
            "params": {
                "name": "schedule_task",
                "arguments": {
                    "prompt": "WORK_SCHEDULE_PROMPT",
                    "delay_secs": 3600,
                    "client_request_id": "reassigned-req"
                }
            }
        }),
    )
    .await;
    assert_eq!(work_create_same_req["result"]["isError"], false);
    assert_eq!(
        work_create_same_req["result"]["structuredContent"]["deduplicated"],
        false
    );

    // 11c. Restart after promotion domain-move: a scheduled prompt that promoted into a running
    // turn under dom_work must NOT be replayed/continued across a restart if BOTH project and
    // account moved back to dom_oss before `recover()`.
    let work_sched_id = work_create_same_req["result"]["structuredContent"]["schedule"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let work_sched_due =
        work_create_same_req["result"]["structuredContent"]["schedule"]["next_fire_at"]
            .as_i64()
            .unwrap();
    fake.script(vec![Step::Hang("running scheduled turn".into())]);
    assert_eq!(e.fire_due_schedules(work_sched_due + 100).unwrap(), 1);
    let _ = work_sched_id;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e.thread(&t_pin).unwrap().unwrap();
        if d.thread.active_turn_id.is_some() && d.queued.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "scheduled turn did not promote before shutdown"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 12. Startup ordering & restart survival: opening an engine with an already-overdue schedule
    // must NOT fire it before startup config and `recover()` run.
    let t3 = e
        .create_thread(&p_oss, &a_oss, "Survives restart", "haiku")
        .unwrap();
    let (_persisted, _) = e
        .create_schedule_for_agent(
            &t3,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "After restart",
                interval_secs: 1,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    let home_dir = e.home().to_path_buf();
    e.shutdown().await;

    // Wait until the schedule is strictly overdue before reopening the engine.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    let fake2 = Fake::default();
    fake2.script(vec![Step::Text("Ran after restart".into())]);
    let cfg2 = nc_server::Config {
        home: home_dir,
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e2 = nc_server::Engine::open(cfg2, std::sync::Arc::new(FakeLauncher(fake2))).unwrap();
    // Before recover() runs, the background scheduler must not have started or fired the overdue task.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(e2.list_schedules(Some(&t3), false).unwrap().len(), 1);
    assert!(e2.thread(&t3).unwrap().unwrap().turns.is_empty());
    assert!(e2.thread(&t3).unwrap().unwrap().queued.is_empty());

    // Move BOTH move_dir and a_move back into dom_oss BEFORE recover() runs (simulating a
    // declarative config change during restart). `t_pin`'s interrupted dom_work scheduled turn
    // must be cancelled with cause="domain_changed" and NEVER continued under dom_oss!
    e2.set_domain(
        Some(&dom_work),
        "work",
        &[work_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e2.set_domain(
        Some(&dom_oss),
        "oss",
        &[
            oss_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e2.assign_account(&a_move, Some(&dom_oss)).unwrap();

    // Once recover() completes, `t_pin`'s scheduled turn ends as domain_changed (not continued),
    // and the scheduler starts and fires `t3`'s overdue task automatically.
    e2.recover().await.unwrap();
    let pin_after_restart = e2.thread(&t_pin).unwrap().unwrap();
    assert_eq!(pin_after_restart.turns.len(), 3);
    assert_eq!(pin_after_restart.thread.active_turn_id, None);
    assert_eq!(
        pin_after_restart.turns.last().unwrap().cause.as_deref(),
        Some("domain_changed")
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e2.thread(&t3).unwrap().unwrap();
        if d.turns.len() == 1 && d.thread.active_turn_id.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "restarted schedule did not run");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    e2.shutdown().await;

    // 13. Legacy schema-19 scheduled continuation across upgrade + domain move:
    // A scheduled turn `u1` produces provider output, gets continued on restart into `u2`
    // (`continues: Some(u1)`, `sender: None`), then upgrades without a `turn_schedule_pins` row
    // and moves domains before the next restart. `recover()` must follow `continues` and fail
    // closed with cause="domain_changed" instead of resuming `u2` under the new domain.
    let fake3a = Fake::default();
    let cfg3a = nc_server::Config {
        home: w.dir.join("home"),
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e3a =
        nc_server::Engine::open(cfg3a, std::sync::Arc::new(FakeLauncher(fake3a.clone()))).unwrap();
    let t_leg = e3a
        .create_thread(&p_move, &a_move, "Legacy Continuation", "haiku")
        .unwrap();
    let (leg_sched, _) = e3a
        .create_schedule_for_agent(
            &t_leg,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "LEGACY_OSS_PROMPT",
                interval_secs: 600,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    fake3a.script(vec![Step::Hang("partial output from u1".into())]);
    assert_eq!(
        e3a.fire_due_schedules(leg_sched.next_fire_at + 100)
            .unwrap(),
        1
    );
    // Wait until u1 has emitted provider output so continuation uses CONTINUE_PROMPT (sender=None).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e3a.thread(&t_leg).unwrap().unwrap();
        let has_provider_out = d
            .items
            .iter()
            .any(|i| i.kind != nc_protocol::ItemKind::UserText);
        if d.thread.active_turn_id.is_some() && has_provider_out {
            break;
        }
        assert!(Instant::now() < deadline, "u1 did not produce output");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    e3a.shutdown().await;

    // First restart (still in dom_oss): u1 continues into u2 with sender=None, which hangs.
    let fake3b = Fake::default();
    fake3b.script(vec![Step::Hang("u2 running".into())]);
    let cfg3b = nc_server::Config {
        home: w.dir.join("home"),
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e3b = nc_server::Engine::open(cfg3b, std::sync::Arc::new(FakeLauncher(fake3b))).unwrap();
    e3b.recover().await.unwrap();
    let u2_id = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let d = e3b.thread(&t_leg).unwrap().unwrap();
            if d.turns.len() == 2 && d.thread.active_turn_id.is_some() {
                assert_eq!(d.turns[1].sender, None);
                assert_eq!(
                    d.turns[1].continues.as_deref(),
                    Some(d.turns[0].id.as_str())
                );
                break d.turns[1].id.clone();
            }
            assert!(Instant::now() < deadline, "u2 continuation did not start");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    };
    e3b.shutdown().await;

    // Second restart simulating a schema-19 -> schema-20 upgrade (empty turn_schedule_pins) plus
    // domain reassignment of move_dir + a_move into dom_work before recover().
    let fake3c = Fake::default();
    let cfg3c = nc_server::Config {
        home: w.dir.join("home"),
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e3c = nc_server::Engine::open(cfg3c, std::sync::Arc::new(FakeLauncher(fake3c))).unwrap();
    e3c.with_store(|s| s.clear_turn_schedule_pin(&u2_id))
        .unwrap();
    e3c.set_domain(
        Some(&dom_oss),
        "oss",
        &[oss_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e3c.set_domain(
        Some(&dom_work),
        "work",
        &[
            work_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e3c.assign_account(&a_move, Some(&dom_work)).unwrap();

    e3c.recover().await.unwrap();
    let leg_after = e3c.thread(&t_leg).unwrap().unwrap();
    assert_eq!(leg_after.turns.len(), 2);
    assert_eq!(leg_after.thread.active_turn_id, None);
    assert_eq!(
        leg_after.turns.last().unwrap().cause.as_deref(),
        Some("domain_changed")
    );
    e3c.shutdown().await;

    // 14. Recovery session reuse across domain oscillation (A -> B -> A without MCP bridge):
    // A schedule pinned to dom_oss survives a restart where an unrelated turn resumes under
    // dom_work (leaving a live recovered session with dom_work authorities and no MCP renewal
    // handle). Moving project + login back to dom_oss before the schedule fires must NOT reuse
    // dom_work's provider process — it must retire it and spawn a fresh process under dom_oss.
    let fake4a = Fake::default();
    let cfg4a = nc_server::Config {
        home: w.dir.join("home"),
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e4a =
        nc_server::Engine::open(cfg4a, std::sync::Arc::new(FakeLauncher(fake4a.clone()))).unwrap();
    // Place move_dir + a_move in dom_oss and create a dom_oss-pinned schedule.
    e4a.set_domain(
        Some(&dom_work),
        "work",
        &[work_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e4a.set_domain(
        Some(&dom_oss),
        "oss",
        &[
            oss_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e4a.assign_account(&a_move, Some(&dom_oss)).unwrap();
    let t_osc = e4a
        .create_thread(&p_move, &a_move, "Oscillating Domain", "haiku")
        .unwrap();
    let (osc_sched, _) = e4a
        .create_schedule_for_agent(
            &t_osc,
            Some(&dom_oss),
            nc_server::engine::schedules::CreateScheduleRequest {
                prompt: "OSS_AFTER_WORK_RECOVERY",
                interval_secs: 600,
                recurring: false,
                max_runs: None,
                client_request_id: None,
            },
        )
        .unwrap();
    // Move to dom_work, start an unrelated hung turn, and shut down.
    e4a.set_domain(
        Some(&dom_oss),
        "oss",
        &[oss_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e4a.set_domain(
        Some(&dom_work),
        "work",
        &[
            work_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e4a.assign_account(&a_move, Some(&dom_work)).unwrap();
    fake4a.script(vec![Step::Hang("unrelated turn in work".into())]);
    e4a.send(&t_osc, "unrelated turn").await.unwrap();
    e4a.shutdown().await;

    // Reopen with NO MCP bridge attached (matching main.rs startup before attach_mcp_bridge),
    // recover the unrelated turn under dom_work so a live dom_work session sits in `runs`.
    let fake4b = Fake::default();
    fake4b.script(vec![Step::Text("resumed in work".into())]);
    let cfg4b = nc_server::Config {
        home: w.dir.join("home"),
        claude: std::path::PathBuf::from("/nix/store/fake/bin/claude"),
        git: nc_server::testkit::git(),
        env: vec![],
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_millis(200),
    };
    let e4b =
        nc_server::Engine::open(cfg4b, std::sync::Arc::new(FakeLauncher(fake4b.clone()))).unwrap();
    e4b.recover().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e4b.thread(&t_osc).unwrap().unwrap();
        if d.turns.len() == 2 && d.thread.active_turn_id.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "recovered dom_work turn did not finish"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let starts_after_work_recovery = fake4b.starts().len();
    assert!(starts_after_work_recovery >= 1);

    // Move move_dir + a_move back to dom_oss and fire the dom_oss-pinned schedule.
    e4b.set_domain(
        Some(&dom_work),
        "work",
        &[work_dir.to_string_lossy().into_owned()],
        &[],
    )
    .unwrap();
    e4b.set_domain(
        Some(&dom_oss),
        "oss",
        &[
            oss_dir.to_string_lossy().into_owned(),
            move_dir.to_string_lossy().into_owned(),
        ],
        &[],
    )
    .unwrap();
    e4b.assign_account(&a_move, Some(&dom_oss)).unwrap();

    fake4b.script(vec![Step::Text("fresh oss process".into())]);
    assert_eq!(
        e4b.fire_due_schedules(osc_sched.next_fire_at + 100)
            .unwrap(),
        1
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d = e4b.thread(&t_osc).unwrap().unwrap();
        if d.turns.len() == 3 && d.thread.active_turn_id.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "scheduled turn did not finish");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        fake4b.starts().len(),
        starts_after_work_recovery + 1,
        "scheduled turn under dom_oss must retire dom_work's recovered session and spawn a fresh process"
    );
    e4b.shutdown().await;
}
