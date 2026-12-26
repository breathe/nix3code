//! Driver for scripts/test-shell-refresh. Never opens the normal server home.
use nc_agent::Provider;
use nc_claude::{
    SpawnConfig, Transport,
    testkit::fake::{Fake, Step},
};
use nc_protocol::{RequestStatus, TurnStatus};
use nc_server::{
    Config, ConfinementMode, Engine, Launcher,
    listener::{self, Server},
};
use nc_trust::{Authority, Verifier, unix_now};
use std::{
    env,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

const STEPS: [&str; 7] = [
    "./probe update",
    "./probe break",
    "./probe blocked",
    "# nc-last\n./probe partial",
    "./probe blocked",
    "# nc-last\n./probe repair",
    "./probe verify",
];

#[derive(Default)]
struct Capture(Fake, Mutex<Vec<(String, String)>>);
impl Launcher for Capture {
    fn launch(&self, cfg: &SpawnConfig) -> std::io::Result<Transport> {
        *self.1.lock().unwrap() = cfg.env.clone();
        Ok(self.0.launch(&cfg.start))
    }
}

#[tokio::main]
async fn main() {
    let kind = env::args().nth(1).unwrap();
    let base = PathBuf::from(env::args().nth(2).unwrap())
        .canonicalize()
        .unwrap();
    let bin = |k: &str| PathBuf::from(env::var(k).unwrap());
    let repo = base.join("repo");
    let cfg = Config {
        home: base.join("state"),
        claude: bin("NIX3CODE_CLAUDE"),
        git: bin("NIX3CODE_GIT"),
        env: env::vars()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "PATH"
                        | "HOME"
                        | "USER"
                        | "LOGNAME"
                        | "TMPDIR"
                        | "SHELL"
                        | "LANG"
                        | "NIX_SSL_CERT_FILE"
                        | "SSL_CERT_FILE"
                        | "TERM"
                )
            })
            .collect(),
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(5),
    };
    let capture = Arc::new(Capture::default());
    let local = kind == "local";
    let (e, account, model) = if local {
        let e = Engine::open(cfg, capture.clone()).unwrap();
        let a = e.add_account("test").unwrap();
        (e, a, "haiku".to_owned())
    } else {
        let provider: Arc<dyn Provider> = match kind.as_str() {
            "claude" => Arc::new(nc_claude::ClaudeProvider::new(
                cfg.claude.clone(),
                cfg.home.join("shims"),
            )),
            "codex" => Arc::new(nc_codex::CodexProvider::new(bin("NIX3CODE_CODEX"))),
            "antigravity" => Arc::new(nc_acp::AntigravityProvider::new(bin("NIX3CODE_AGY"))),
            _ => panic!("unknown provider"),
        };
        let model = if kind == "claude" {
            "haiku"
        } else {
            provider.default_model()
        }
        .to_owned();
        let e = Engine::open_with_providers(cfg, vec![provider]).unwrap();
        e.set_confinement_mode(ConfinementMode::Required);
        let a = e.add_account_for(&kind, "test", None).unwrap();
        let login = e.login_start(&a).await.unwrap();
        eprintln!("Sign in at {}", login.url);
        let mut code = String::new();
        if let Some(device) = login.user_code {
            eprintln!("Enter {device} there, then press Return here")
        } else {
            eprintln!("Paste the returned code here")
        };
        std::io::stdin().read_line(&mut code).unwrap();
        assert!(e.login_finish(&a, &code).await.unwrap().signed_in);
        (e, a, model)
    };
    e.set_provable(base.join("evaluate"));
    let authority = Authority::generate();
    let verifier = Verifier::new(authority.public(), unix_now() - 5);
    let server = Arc::new(Server::new(
        e.clone(),
        authority,
        verifier,
        "trial".into(),
        Arc::new(nc_server::tailnet::LocalApi::default()),
    ));
    let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bridge = env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("nix3code");
    server.attach_mcp_bridge(sock.local_addr().unwrap(), bridge);
    tokio::spawn(listener::serve_mcp(sock, server));
    let p = e.add_project(&repo, "trial").unwrap();
    let t = e
        .create_thread(&p, &account, "Shell trial", &model)
        .unwrap();
    if local {
        capture.0.script(vec![Step::Text("ready".into())]);
        e.send(&t, "start").await.unwrap();
        let vars = capture.1.lock().unwrap().clone();
        for step in STEPS {
            let status = tokio::process::Command::new("bash")
                .env_clear()
                .envs(vars.clone())
                .current_dir(&repo)
                .args(["-c", step])
                .status()
                .await
                .unwrap();
            assert_eq!(
                status.code(),
                Some(if step == "./probe blocked" { 125 } else { 0 }),
                "{step}"
            );
        }
    } else {
        let prompt = format!(
            "Run exactly these seven commands sequentially in this turn. Use your ordinary shell tool once per backtick block. Preserve each first-line comment. Continue after intentional errors. Use no other tools, commands or wrappers.\n{}",
            STEPS.map(|s| format!("`{s}`")).join("\n")
        );
        let turn = e.send(&t, &prompt).await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(240), async {
            loop {
                let d = e.thread(&t).unwrap().unwrap();
                for r in d
                    .requests
                    .iter()
                    .filter(|r| r.status == RequestStatus::Pending)
                {
                    let command = match r.tool_name.as_str() {
                        "Bash" => r.input["command"].as_str(),
                        "run_command" => r.input["CommandLine"].as_str(),
                        _ => None,
                    };
                    let ok = command.is_some_and(|c| STEPS.contains(&c));
                    e.respond(&t, &r.id, ok).await.unwrap();
                    if !ok {
                        return false;
                    }
                }
                if let Some(v) = d
                    .turns
                    .iter()
                    .find(|v| v.id == turn && v.ended_at.is_some())
                {
                    return v.status == TurnStatus::Completed;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await;
        e.shutdown().await;
        assert!(
            matches!(result, Ok(true)),
            "unexpected request, timeout or failed turn"
        );
        return;
    }
    e.shutdown().await;
}
