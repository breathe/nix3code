//! Local JSON-lines transport. Approval is a separate owner action on the server.
use nc_client::external::External;
use serde::Deserialize;
use serde_json::json;
use std::io::{BufRead, Write};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Connect,
    Read {
        #[serde(default)]
        after: u32,
    },
    Send {
        request_id: String,
        text: String,
    },
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, server, thread] = args.as_slice() else {
        eprintln!("usage: nix3code-agent HOST:PORT THREAD");
        std::process::exit(2);
    };
    let mut client = External::new(server.clone(), thread.clone());
    println!(
        "{}",
        json!({"public_key":client.public_key(),"thread_id":thread})
    );
    std::io::stdout().flush()?;
    for line in std::io::stdin().lock().lines() {
        let result = match serde_json::from_str(&line?) {
            Ok(Request::Connect) => client
                .connect()
                .await
                .map(|connected| json!({"connected":connected})),
            Ok(Request::Read { after }) => client.read(after).await,
            Ok(Request::Send { request_id, text }) => client.send(&request_id, &text).await,
            Err(_) => Err(nc_client::Error::Io("invalid connector request".into())),
        };
        println!(
            "{}",
            match result {
                Ok(value) => json!({"ok":value}),
                Err(e) => json!({"error":e.to_string()}),
            }
        );
        std::io::stdout().flush()?;
    }
    Ok(())
}
