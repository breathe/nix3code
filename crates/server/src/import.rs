//! Owner-side one-shot handoff. The normal server never opens a native login.
//! This directory is inside the server's private, sandbox-excluded state.
use crate::Engine;
use serde_json::Value;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::{fs, path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// The CLI holds both ends while writing. Only the FIFO name is in the
/// filesystem. Even an interrupted import leaves no token in the inbox.
pub async fn handoff(home: &Path, id: &str, domain: &str, session: Value) -> Result<(), Error> {
    let dir = home.join("imports");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)?;
    let path = dir.join(uuid::Uuid::parse_str(id)?.to_string());
    let packet = serde_json::to_vec(&serde_json::json!({"domain":domain,"login":session}))?;
    let size = u16::try_from(packet.len())?;
    let mkfifo = option_env!("NIX3CODE_PINNED_MKFIFO").unwrap_or("mkfifo");
    if !std::process::Command::new(mkfifo)
        .args(["-m", "600"])
        .arg(&path)
        .status()?
        .success()
    {
        return Err("cannot create private import pipe".into());
    }
    let inode = fs::symlink_metadata(&path)?.ino();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
        let mut pipe = tokio::net::unix::pipe::Sender::from_file(file)?;
        pipe.write_u16(size).await?;
        pipe.write_all(&packet).await?;
        while fs::symlink_metadata(&path).is_ok_and(|m| m.ino() == inode) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok::<(), Error>(())
    })
    .await;
    if !matches!(result, Ok(Ok(()))) && fs::symlink_metadata(&path).is_ok_and(|m| m.ino() == inode)
    {
        let _ = fs::remove_file(path);
    }
    result.map_err(|_| "import not accepted; check server, domain and configured workspace")?
}

impl Engine {
    pub fn watch_imports(&self) -> Option<tokio::task::JoinHandle<()>> {
        let ids = self.catalog().import_ids;
        if ids.is_empty() || self.confinement_label() == "unconfined" {
            return None;
        }
        let engine = self.clone();
        Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                for id in &ids {
                    match engine.consume_import(id).await {
                        Ok(true) => {
                            let _ = engine.check_account(id).await;
                        }
                        Ok(false) => {}
                        Err(_) => tracing::warn!(%id,"Codex import rejected"),
                    }
                }
            }
        }))
    }

    async fn consume_import(&self, id: &str) -> Result<bool, Error> {
        let path = self
            .home()
            .join("imports")
            .join(uuid::Uuid::parse_str(id)?.to_string());
        if !path.try_exists()? {
            return Ok(false);
        }
        let meta = fs::symlink_metadata(&path)?;
        if !meta.file_type().is_fifo() {
            return Err("invalid handoff".into());
        }
        if meta.modified()?.elapsed()? > Duration::from_secs(15) {
            fs::remove_file(path)?;
            return Ok(false);
        }
        let mut pipe = tokio::net::unix::pipe::OpenOptions::new().open_receiver(&path)?;
        let bytes = tokio::time::timeout(Duration::from_secs(2), async {
            let mut bytes = vec![0; pipe.read_u16().await? as usize];
            pipe.read_exact(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        })
        .await??;
        let packet: Value = serde_json::from_slice(&bytes)?;
        let mut bindings = self.inner.subscriptions.lock().unwrap();
        let slot = bindings
            .as_mut()
            .and_then(|s| s.get_mut(id))
            .ok_or("unknown subscription")?;
        if slot.domain.as_deref() != packet["domain"].as_str() {
            return Err("wrong domain".into());
        }
        let auth = nc_codex::provider::access_only(
            &packet["login"],
            slot.import_workspace.as_deref().ok_or("import disabled")?,
        )?;
        if fs::symlink_metadata(&path)?.ino() != meta.ino() {
            return Err("import changed".into());
        }
        fs::remove_file(path)?;
        slot.imported = Some(auth);
        Ok(true)
    }
}
