//! Domain-scoped thread discovery (`list`, `search`, `read`) and bounded peer messaging
//! (`thread_send`, one-shot peer review queueing, and in-flight deduplication).

use nc_protocol::{Event, Sender, ThreadDetail};
use nc_store::ThreadSearchHit;

use super::super::{Engine, Error, Result, new_id};
use super::{SendReceipt, ThreadListEntry, review_pair, send_pair, thread_domain_id};

fn usage_window_since_ms(window_hours: Option<u32>) -> Result<Option<i64>> {
    match window_hours {
        None => Ok(None),
        Some(h) if (1..=8760).contains(&h) => Ok(Some(
            super::super::now_ms().saturating_sub(i64::from(h) * 3_600_000),
        )),
        Some(_) => Err(Error::Invalid(
            "window_hours must be between 1 and 8760".into(),
        )),
    }
}

type SendKey = (String, String, String);
type SendWatchRx = tokio::sync::watch::Receiver<Option<std::result::Result<SendReceipt, String>>>;
type SendWatchTx = tokio::sync::watch::Sender<Option<std::result::Result<SendReceipt, String>>>;

struct InFlightSendGuard {
    map: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<SendKey, SendWatchRx>>>,
    key: SendKey,
    tx: Option<SendWatchTx>,
}

impl InFlightSendGuard {
    fn finish(mut self, result: std::result::Result<SendReceipt, String>) {
        self.map.lock().unwrap().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
    }
}

impl Drop for InFlightSendGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            self.map.lock().unwrap().remove(&self.key);
            let _ = tx.send(Some(Err("thread_send cancelled before completion".into())));
        }
    }
}

impl Engine {
    /// List threads strictly within the caller thread's authorization domain.
    pub fn list_threads_in_domain(
        &self,
        caller_thread_id: &str,
        project_id: Option<&str>,
        parent_thread_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> Result<Vec<ThreadListEntry>> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;

        let entries = shell
            .threads
            .iter()
            .filter(|t| thread_domain_id(&shell, t).is_ok_and(|domain| domain == caller_domain))
            .filter(|t| include_archived || !t.archived)
            .filter(|t| project_id.is_none_or(|p| t.project_id == p))
            .filter(|t| parent_thread_id.is_none_or(|p| t.parent_thread_id.as_deref() == Some(p)))
            .take(limit.clamp(1, 100))
            .map(|t| {
                let provider = shell
                    .accounts
                    .iter()
                    .find(|a| a.id == t.account_id)
                    .map(|a| a.provider.clone())
                    .unwrap_or_default();
                ThreadListEntry {
                    id: t.id.clone(),
                    title: t.title.clone(),
                    project_id: t.project_id.clone(),
                    account_id: t.account_id.clone(),
                    provider,
                    model: t.model.clone(),
                    permission_mode: t.permission_mode.clone(),
                    status: t.status,
                    parent_thread_id: t.parent_thread_id.clone(),
                    pending_requests: t.pending_requests,
                    archived: t.archived,
                    updated_at: t.updated_at,
                }
            })
            .collect();
        Ok(entries)
    }

    /// Search threads strictly within the caller thread's authorization domain.
    pub fn search_threads_in_domain(
        &self,
        caller_thread_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<ThreadSearchHit>> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;

        // Fetch extra candidates so domain filtering doesn't starve the requested limit.
        let fetch = limit.clamp(1, 50).saturating_mul(4).min(100);
        let hits = self
            .inner
            .store
            .lock()
            .unwrap()
            .search_threads(query, fetch)?;
        let filtered = hits
            .into_iter()
            .filter(|hit| {
                shell
                    .threads
                    .iter()
                    .find(|t| t.id == hit.thread_id)
                    .is_some_and(|t| {
                        thread_domain_id(&shell, t).is_ok_and(|domain| domain == caller_domain)
                    })
            })
            .take(limit.clamp(1, 50))
            .collect();
        Ok(filtered)
    }

    /// Read a thread on behalf of `caller_thread_id`, enforcing that both threads belong to
    /// the same authorization domain (or both are outside any domain).
    pub fn read_thread_for_agent(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
    ) -> Result<ThreadDetail> {
        let shell = self.execution_shell()?;
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let target = shell
            .threads
            .iter()
            .find(|t| t.id == target_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))?;
        if thread_domain_id(&shell, caller)? != thread_domain_id(&shell, target)? {
            return Err(Error::Invalid(format!(
                "thread {target_thread_id} belongs to another authorization domain"
            )));
        }
        self.thread(target_thread_id)?
            .ok_or_else(|| Error::NotFound(format!("thread {target_thread_id}")))
    }

    /// Register the return address and queue the request under one writer lock.
    /// Only an authenticated caller with both send and read may opt in via MCP.
    pub fn queue_review(
        &self,
        caller_id: &str,
        target_id: &str,
        message: &str,
        request_id: &str,
    ) -> Result<SendReceipt> {
        let request_id = request_id.trim();
        if request_id.is_empty() || message.trim().is_empty() {
            return Err(Error::Invalid(
                "review requires a message and client_request_id".into(),
            ));
        }
        let mut store = self.inner.store.lock().unwrap();
        let shell = self.inner.restrict_subscriptions(store.shell()?);
        let (caller, target) = review_pair(&shell, caller_id, target_id)?;
        if let Some((id, delivery, review)) =
            store.get_send_receipt(caller_id, target_id, request_id)?
        {
            if !review {
                return Err(Error::Invalid(
                    "client_request_id already used without notification".into(),
                ));
            }
            return Ok(SendReceipt {
                thread_id: target.id.clone(),
                id,
                delivery,
                deduplicated: true,
            });
        }
        let id = new_id();
        let event = Event::MessageQueued {
            review: true,
            thread_id: target.id.clone(),
            message_id: id.clone(),
            text: message.trim().to_owned(),
            sender: Some(Sender::Agent {
                thread_id: caller.id.clone(),
                title: caller.title.clone(),
            }),
        };
        self.inner
            .append_locked(&mut store, vec![event], Some(request_id))?;
        let _ = self.inner.idle.send(target.id.clone());
        Ok(SendReceipt {
            thread_id: target.id.clone(),
            id,
            delivery: "queued".into(),
            deduplicated: false,
        })
    }

    /// Cancel a pending peer-review return notice (while queued or after its turn started)
    /// without interrupting the reviewer's turn. When `caller` is `Some((caller_id, pinned_domain))`,
    /// validates the grant's pinned domain and caller/reviewer domain membership under the same
    /// store lock before probing pending reviews (preventing cross-domain existence oracles and
    /// concurrent domain-move races), and requires `caller_id` to be the original requester.
    pub fn cancel_review(
        &self,
        caller: Option<(&str, Option<&str>)>,
        reviewer_id: &str,
        receipt_or_binding: &str,
    ) -> Result<bool> {
        let receipt_or_binding = receipt_or_binding.trim();
        if receipt_or_binding.is_empty() {
            return Err(Error::Invalid(
                "review_cancel requires a non-empty receipt_id".into(),
            ));
        }
        let mut store = self.inner.store.lock().unwrap();
        if let Some((caller_id, pinned_domain)) = caller {
            let shell = self.inner.restrict_subscriptions(store.shell()?);
            let caller_thread = shell
                .threads
                .iter()
                .find(|t| t.id == caller_id)
                .ok_or_else(|| Error::NotFound(format!("thread {caller_id}")))?;
            let reviewer_thread = shell
                .threads
                .iter()
                .find(|t| t.id == reviewer_id)
                .ok_or_else(|| Error::NotFound(format!("thread {reviewer_id}")))?;
            let caller_domain = thread_domain_id(&shell, caller_thread)?;
            if caller_domain != pinned_domain {
                return Err(Error::Invalid("thread authorization domain changed".into()));
            }
            if caller_domain != thread_domain_id(&shell, reviewer_thread)? {
                return Err(Error::Invalid(format!(
                    "thread {reviewer_id} belongs to another authorization domain"
                )));
            }
        }
        let Some(pending) = store.pending_review_for(reviewer_id, receipt_or_binding)? else {
            return Ok(false);
        };
        if let Some((caller_id, _)) = caller
            && pending.caller != caller_id
        {
            return Err(Error::Invalid(format!(
                "thread {caller_id} did not request review {receipt_or_binding}"
            )));
        }
        self.inner.append_locked(
            &mut store,
            vec![Event::ReviewCancelled {
                thread_id: reviewer_id.to_owned(),
                binding: pending.binding,
            }],
            None,
        )?;
        Ok(true)
    }

    /// Aggregate recorded turn counts and reported USD costs across the server store,
    /// optionally bounded by `project_id` and a rolling lookback `window_hours` (`1..=8760`).
    pub fn usage_summary(
        &self,
        project_id: Option<&str>,
        window_hours: Option<u32>,
    ) -> Result<nc_protocol::wire::ops::UsageSummary> {
        let since_ms = usage_window_since_ms(window_hours)?;
        Ok(self
            .inner
            .store
            .lock()
            .unwrap()
            .usage_summary(since_ms, None, project_id)?)
    }

    /// Domain-scoped usage summary for an MCP agent: verifies the caller still belongs to the
    /// grant's pinned `expected_domain` and aggregates turn history under one store lock
    /// (matching `thread_list`/`thread_read` domain semantics so out-of-domain projects and
    /// concurrent domain moves are rejected atomically).
    pub fn usage_summary_for_agent(
        &self,
        caller_thread_id: &str,
        expected_domain: Option<&str>,
        project_id: Option<&str>,
        window_hours: Option<u32>,
    ) -> Result<nc_protocol::wire::ops::UsageSummary> {
        let since_ms = usage_window_since_ms(window_hours)?;
        let store = self.inner.store.lock().unwrap();
        let shell = self.inner.restrict_subscriptions(store.shell()?);
        let caller = shell
            .threads
            .iter()
            .find(|t| t.id == caller_thread_id)
            .ok_or_else(|| Error::NotFound(format!("thread {caller_thread_id}")))?;
        let caller_domain = thread_domain_id(&shell, caller)?;
        if caller_domain != expected_domain {
            return Err(Error::Invalid("thread authorization domain changed".into()));
        }
        let allowed: std::collections::HashSet<String> = shell
            .threads
            .iter()
            .filter(|t| thread_domain_id(&shell, t).is_ok_and(|d| d == caller_domain))
            .map(|t| t.id.clone())
            .collect();
        Ok(store.usage_summary(since_ms, Some(&allowed), project_id)?)
    }

    /// Send a server-stamped agent message from `caller_thread_id` to `target_thread_id`.
    /// Enforces same authorization domain, target reach subset (anti-relay-laundering),
    /// fail-closed cross-provider permission bounds, idempotency via `client_request_id`,
    /// and hop/budget limits.
    pub async fn send_to_thread(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
        message: &str,
        mode: &str,
        client_request_id: Option<&str>,
    ) -> Result<SendReceipt> {
        let message = message.trim();
        if message.is_empty() {
            return Err(Error::Invalid(
                "thread_send requires a non-empty message".into(),
            ));
        }
        if caller_thread_id == target_thread_id {
            return Err(Error::Invalid(
                "thread_send cannot target the calling thread itself".into(),
            ));
        }
        if !matches!(mode, "auto" | "queue" | "steer") {
            return Err(Error::Invalid(format!(
                "unsupported thread_send mode {mode:?} (expected auto, queue, or steer)"
            )));
        }

        let req_key = client_request_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|id| {
                (
                    caller_thread_id.to_owned(),
                    target_thread_id.to_owned(),
                    id.to_owned(),
                )
            });

        // Coordinate concurrent retries and check SQLite-persisted receipts atomically so
        // simultaneous calls with the same `client_request_id` cannot duplicate delivery, and
        // retries after a server restart still return the original receipt.
        let mut inflight_guard: Option<InFlightSendGuard> = None;
        if let Some(ref key) = req_key {
            let existing_rx = {
                let mut inflight = self.inner.in_flight_sends.lock().unwrap();
                if let Some(rx) = inflight.get(key) {
                    Some(rx.clone())
                } else {
                    if let Some((id, delivery, review)) = self
                        .inner
                        .store
                        .lock()
                        .unwrap()
                        .get_send_receipt(&key.0, &key.1, &key.2)?
                    {
                        if review {
                            return Err(Error::Invalid(
                                "client_request_id already used for a review".into(),
                            ));
                        }
                        return Ok(SendReceipt {
                            thread_id: target_thread_id.to_owned(),
                            id,
                            delivery,
                            deduplicated: true,
                        });
                    }
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    inflight.insert(key.clone(), rx);
                    inflight_guard = Some(InFlightSendGuard {
                        map: self.inner.in_flight_sends.clone(),
                        key: key.clone(),
                        tx: Some(tx),
                    });
                    None
                }
            };
            if let Some(mut rx) = existing_rx {
                let outcome = loop {
                    if let Some(res) = rx.borrow().clone() {
                        break res;
                    }
                    if rx.changed().await.is_err() {
                        break Err("in-flight thread_send leader dropped".into());
                    }
                };
                return match outcome {
                    Ok(prev) => Ok(SendReceipt {
                        deduplicated: true,
                        ..prev
                    }),
                    Err(err) => Err(Error::Invalid(err)),
                };
            }
        }

        let result = self
            .execute_thread_send(
                caller_thread_id,
                target_thread_id,
                message,
                mode,
                req_key.as_ref().map(|k| k.2.as_str()),
            )
            .await;

        match result {
            Ok(receipt) => {
                if let Some(guard) = inflight_guard {
                    guard.finish(Ok(receipt.clone()));
                }
                Ok(receipt)
            }
            Err(err) => {
                if let Some(guard) = inflight_guard {
                    guard.finish(Err(err.to_string()));
                }
                Err(err)
            }
        }
    }

    async fn execute_thread_send(
        &self,
        caller_thread_id: &str,
        target_thread_id: &str,
        message: &str,
        mode: &str,
        request_id: Option<&str>,
    ) -> Result<SendReceipt> {
        let shell = self.execution_shell()?;
        let (caller, target) = send_pair(&shell, caller_thread_id, target_thread_id)?;
        let sender = Some(Sender::Agent {
            thread_id: caller.id.clone(),
            title: caller.title.clone(),
        });

        let (id, delivery) = match mode {
            "queue" => (
                self.queue_from(target_thread_id, message, sender, request_id)?,
                "queued",
            ),
            "steer" => {
                self.steer_from(target_thread_id, message, sender, request_id)
                    .await?
            }
            _ if target.active_turn_id.is_some() => {
                self.steer_from(target_thread_id, message, sender, request_id)
                    .await?
            }
            _ => {
                self.send_from(target_thread_id, message, sender, request_id)
                    .await?
            }
        };

        Ok(SendReceipt {
            thread_id: target_thread_id.to_owned(),
            id,
            delivery: delivery.into(),
            deduplicated: false,
        })
    }
}
