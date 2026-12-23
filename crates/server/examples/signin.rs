//! The first half of a real sign-in against the pinned `claude`: a new login reports signed
//! out, and starting its sign-in yields Claude's page without opening a browser here. The
//! second half needs a person: give the code the page shows as the second argument's answer.
//!
//! nix develop -c cargo run -p nc-server --example signin

use std::sync::Arc;
use std::time::Duration;

use nc_server::{Config, Engine, ProcessLauncher};

#[tokio::main]
async fn main() {
    let base = std::env::temp_dir().join(format!("nc-signin-{}", std::process::id()));
    let cfg = Config {
        home: base.join("home"),
        git: nc_server::testkit::git(),
        claude: std::env::var("NIX3CODE_CLAUDE")
            .expect("NIX3CODE_CLAUDE (run inside nix develop)")
            .into(),
        env: std::env::vars().collect(),
        permission_mode: "default".into(),
        interrupt_grace: Duration::from_secs(10),
    };
    let e = Engine::open(cfg, Arc::new(ProcessLauncher)).unwrap();
    let a = e.add_account("scratch", None).unwrap();
    let state = e.check_account(&a).await.unwrap();
    println!("new login signed in: {}", state.signed_in);
    let started = e.login_start(&a).await.unwrap();
    let url = started.url;
    println!(
        "sign-in page: {}…",
        url.split('?').next().unwrap_or_default()
    );
    if std::env::args().nth(1).as_deref() == Some("--finish") {
        println!("open this, then type the code it shows:\n{url}");
        let mut code = String::new();
        std::io::stdin().read_line(&mut code).unwrap();
        let state = e.login_finish(&a, &code).await.unwrap();
        println!("signed in: {} as {:?}", state.signed_in, state.email);
    }
    drop(e);
    let _ = std::fs::remove_dir_all(&base);
}
