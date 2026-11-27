//! Spike: the smallest Rust core that exercises UniFFI async calls and streaming into Swift.

use std::sync::Arc;
use std::time::Duration;

uniffi::setup_scaffolding!();

#[derive(Debug, uniffi::Error)]
pub enum CoreError {
    EmptyName,
}

impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("name must not be empty")
    }
}

impl std::error::Error for CoreError {}

/// An async call: Swift `await`s it; Rust sleeps on its own tokio runtime.
#[uniffi::export(async_runtime = "tokio")]
pub async fn fetch_greeting(name: String) -> Result<String, CoreError> {
    if name.is_empty() {
        return Err(CoreError::EmptyName);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(format!("Hello, {name}, from Rust"))
}

/// Push streaming: Rust calls a Swift-implemented trait once per event.
#[uniffi::export(with_foreign)]
pub trait TickListener: Send + Sync {
    fn on_tick(&self, n: u32);
    fn on_done(&self);
}

#[uniffi::export(async_runtime = "tokio")]
pub async fn stream_ticks(count: u32, interval_ms: u64, listener: Arc<dyn TickListener>) {
    let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
    interval.tick().await;
    for n in 1..=count {
        interval.tick().await;
        listener.on_tick(n);
    }
    listener.on_done();
}

/// Pull streaming: Swift loops `await stream.next()` until nil, which maps onto `AsyncSequence`.
#[derive(uniffi::Object)]
pub struct TickStream {
    rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<u32>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl TickStream {
    #[uniffi::constructor]
    pub fn new(count: u32, interval_ms: u64) -> Arc<Self> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        runtime().spawn(async move {
            for n in 1..=count {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                if tx.send(n).await.is_err() {
                    return;
                }
            }
        });
        Arc::new(Self { rx: tokio::sync::Mutex::new(rx) })
    }

    pub async fn next(&self) -> Option<u32> {
        self.rx.lock().await.recv().await
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("tokio runtime")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn greeting() {
        assert_eq!(fetch_greeting("a".into()).await.unwrap(), "Hello, a, from Rust");
        assert!(fetch_greeting(String::new()).await.is_err());
    }
}
