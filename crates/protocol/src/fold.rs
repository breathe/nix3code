//! The same folds the store's projections make, in memory, for clients: a snapshot plus the
//! events after it gives the state the server would give. `nc-store`'s tests check that the
//! two agree.

use crate::{
    Event, Item, ItemStatus, Request, RequestStatus, Resolution, Shell, Stored, Thread,
    ThreadDetail, ThreadStatus, Turn, TurnStatus,
};

impl Shell {
    /// Fold a logged event in. Item events don't change the shell and are ignored.
    pub fn apply(&mut self, s: &Stored) {
        if s.seq <= self.seq {
            return;
        }
        self.seq = s.seq;
        use crate::ReviewChange;
        match s.event.review_change() {
            Some(ReviewChange::Requested {
                caller,
                reviewer,
                message,
            }) => self.reviews.push(crate::PendingReview {
                caller: caller.into(),
                reviewer: reviewer.into(),
                message: message.into(),
                binding: message.into(),
            }),
            Some(ReviewChange::Bind { reviewer, from, to }) => self.reviews.retain_mut(|r| {
                if r.reviewer == reviewer && r.binding == from {
                    let Some(turn) = to else { return false };
                    r.binding = turn.into();
                }
                true
            }),
            Some(ReviewChange::CancelThread(id)) => {
                self.reviews.retain(|r| r.caller != id && r.reviewer != id)
            }
            None => {}
        }
        match &s.event {
            Event::ProjectAdded {
                project_id,
                path,
                name,
            } => self.projects.push(crate::Project {
                id: project_id.clone(),
                path: path.clone(),
                name: name.clone(),
            }),
            Event::AccountAdded {
                account_id,
                provider,
                label,
                config_dir,
            } => self.accounts.push(crate::Account {
                id: account_id.clone(),
                provider: provider.clone(),
                label: label.clone(),
                config_dir: config_dir.clone(),
                signed_in: None,
                email: None,
                domain_id: None,
            }),
            Event::AccountAssigned {
                account_id,
                domain_id,
            } => {
                if let Some(a) = self.accounts.iter_mut().find(|a| &a.id == account_id) {
                    a.domain_id = domain_id.clone();
                }
            }
            Event::DomainSet {
                domain_id,
                name,
                roots,
                authorities,
            } => {
                let domain = crate::Domain {
                    id: domain_id.clone(),
                    name: name.clone(),
                    roots: roots.clone(),
                    authorities: authorities.clone(),
                };
                match self.domains.iter_mut().find(|d| &d.id == domain_id) {
                    Some(d) => *d = domain,
                    None => self.domains.push(domain),
                }
            }
            Event::AccountChecked {
                account_id,
                signed_in,
                email,
            } => {
                if let Some(a) = self.accounts.iter_mut().find(|a| &a.id == account_id) {
                    a.signed_in = Some(*signed_in);
                    a.email = email.clone();
                }
            }
            Event::ThreadCreated {
                thread_id,
                project_id,
                account_id,
                title,
                model,
                permission_mode,
                provider_session_id,
                add_dirs,
                worktree,
                parent_thread_id,
            } => self.threads.push(Thread {
                id: thread_id.clone(),
                project_id: project_id.clone(),
                account_id: account_id.clone(),
                title: title.clone(),
                model: model.clone(),
                permission_mode: permission_mode
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
                provider_session_id: provider_session_id.clone(),
                add_dirs: add_dirs.clone(),
                worktree: worktree.clone(),
                parent_thread_id: parent_thread_id.clone(),
                pinned: false,
                archived: false,
                status: ThreadStatus::Idle,
                active_turn_id: None,
                pending_requests: 0,
                last_seq: s.seq,
                created_at: s.at,
                updated_at: s.at,
            }),
            Event::ThreadDeleted { thread_id } => {
                self.threads.retain(|t| t.id != *thread_id);
            }
            e => {
                let Some(t) = e
                    .thread_id()
                    .and_then(|id| self.threads.iter_mut().find(|t| t.id == id))
                else {
                    return;
                };
                thread_summary(t, s);
            }
        }
        self.threads.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
    }
}

/// What every thread event does to the thread's own row.
fn thread_summary(t: &mut Thread, s: &Stored) {
    t.last_seq = s.seq;
    t.updated_at = s.at;
    match &s.event {
        Event::SessionBound {
            provider_session_id,
            ..
        } => {
            t.provider_session_id = provider_session_id.clone();
        }
        Event::ThreadModeSet {
            permission_mode, ..
        } => {
            t.permission_mode = permission_mode.clone();
        }
        Event::ThreadRenamed { title, .. } => {
            t.title = title.clone();
        }
        Event::ThreadPinned { pinned, .. } => {
            t.pinned = *pinned;
        }
        Event::ThreadArchived { archived, .. } => {
            t.archived = *archived;
        }
        Event::TurnStarted { turn_id, .. } => {
            t.status = ThreadStatus::Running;
            t.active_turn_id = Some(turn_id.clone());
        }
        Event::RequestOpened { .. } => {
            t.pending_requests += 1;
            t.status = ThreadStatus::Waiting;
        }
        Event::RequestResolved { .. } => {
            t.pending_requests = t.pending_requests.saturating_sub(1);
            t.status = match (&t.active_turn_id, t.pending_requests) {
                (None, _) => ThreadStatus::Idle,
                (Some(_), 0) => ThreadStatus::Running,
                (Some(_), _) => ThreadStatus::Waiting,
            };
        }
        Event::TurnEnded { .. } => {
            t.status = ThreadStatus::Idle;
            t.active_turn_id = None;
            t.pending_requests = 0;
        }
        _ => {}
    }
}

impl ThreadDetail {
    /// Fold one of this thread's logged events in. Others, and ones already folded, are ignored.
    pub fn apply(&mut self, s: &Stored) {
        if s.seq <= self.thread.last_seq || s.event.thread_id() != Some(self.thread.id.as_str()) {
            return;
        }
        thread_summary(&mut self.thread, s);
        match &s.event {
            Event::TurnStarted {
                turn_id,
                continues,
                origin,
                sender,
                ..
            } => self.turns.push(Turn {
                id: turn_id.clone(),
                ordinal: self.turns.len() as u32 + 1,
                status: TurnStatus::Running,
                continues: continues.clone(),
                origin: origin.clone(),
                sender: sender.clone(),
                cause: None,
                error: None,
                cost_usd: None,
                started_at: s.at,
                ended_at: None,
                checkpoint: None,
                rolled_back: false,
            }),
            Event::ItemStarted {
                turn_id,
                item_id,
                kind,
                text,
                tool,
                sender,
                ..
            } => self.items.push(Item {
                id: item_id.clone(),
                turn_id: turn_id.clone(),
                ordinal: self.items.len() as u32 + 1,
                kind: *kind,
                status: ItemStatus::Streaming,
                text: text.clone(),
                tool: tool.clone(),
                result: None,
                is_error: false,
                sender: sender.clone(),
            }),
            Event::ItemTextAppended { item_id, text, .. } => {
                if let Some(i) = self.items.iter_mut().find(|i| i.id == *item_id) {
                    i.text.push_str(text);
                }
            }
            Event::ItemFinished {
                item_id,
                text,
                tool_input,
                aborted,
                ..
            } => {
                if let Some(i) = self.items.iter_mut().find(|i| i.id == *item_id) {
                    i.status = if *aborted {
                        ItemStatus::Aborted
                    } else {
                        ItemStatus::Done
                    };
                    if let Some(text) = text {
                        i.text = text.clone();
                    }
                    if let (Some(tool), Some(input)) = (&mut i.tool, tool_input) {
                        tool.input = input.clone();
                    }
                }
            }
            Event::ToolResultRecorded {
                item_id,
                content,
                is_error,
                ..
            } => {
                if let Some(i) = self.items.iter_mut().find(|i| i.id == *item_id) {
                    i.result = Some(content.clone());
                    i.is_error = *is_error;
                }
            }
            Event::RequestOpened {
                turn_id,
                request_id,
                item_id,
                tool_name,
                input,
                description,
                ..
            } => self.requests.push(Request {
                id: request_id.clone(),
                turn_id: turn_id.clone(),
                item_id: item_id.clone(),
                tool_name: tool_name.clone(),
                input: input.clone(),
                description: description.clone(),
                status: RequestStatus::Pending,
            }),
            Event::RequestResolved {
                request_id,
                resolution,
                ..
            } => {
                if let Some(r) = self.requests.iter_mut().find(|r| r.id == *request_id) {
                    r.status = match resolution {
                        Resolution::Allowed => RequestStatus::Allowed,
                        Resolution::Denied => RequestStatus::Denied,
                        Resolution::Expired => RequestStatus::Expired,
                    };
                }
            }
            Event::TurnEnded {
                turn_id,
                outcome,
                cause,
                error,
                cost_usd,
                ..
            } => {
                if let Some(t) = self.turns.iter_mut().find(|t| t.id == *turn_id) {
                    t.status = (*outcome).into();
                    t.cause = cause.clone();
                    t.error = error.clone();
                    t.cost_usd = *cost_usd;
                    t.ended_at = Some(s.at);
                }
                for r in self
                    .requests
                    .iter_mut()
                    .filter(|r| r.turn_id == *turn_id && r.status == RequestStatus::Pending)
                {
                    r.status = RequestStatus::Expired;
                }
                for i in self
                    .items
                    .iter_mut()
                    .filter(|i| i.turn_id == *turn_id && i.status == ItemStatus::Streaming)
                {
                    i.status = ItemStatus::Aborted;
                }
            }
            Event::TurnCheckpointed {
                turn_id,
                checkpoint,
                ..
            } => {
                if let Some(t) = self.turns.iter_mut().find(|t| t.id == *turn_id) {
                    t.checkpoint = Some(checkpoint.clone());
                }
            }
            Event::MessageQueued {
                message_id,
                text,
                sender,
                ..
            } => self.queued.push(crate::QueuedMessage {
                id: message_id.clone(),
                text: text.clone(),
                sender: sender.clone(),
            }),
            Event::MessageEdited {
                message_id, text, ..
            } => {
                if let Some(q) = self.queued.iter_mut().find(|q| &q.id == message_id) {
                    q.text = text.clone();
                }
            }
            Event::MessageReordered {
                message_id, index, ..
            } => {
                if let Some(pos) = self.queued.iter().position(|q| &q.id == message_id) {
                    let item = self.queued.remove(pos);
                    let target = (*index as usize).min(self.queued.len());
                    self.queued.insert(target, item);
                }
            }
            Event::MessageUnqueued { message_id, .. } => {
                self.queued.retain(|q| &q.id != message_id)
            }
            Event::TurnRolledBack {
                target_turn_id,
                to_before,
                ..
            } => {
                if let Some(pos) = self.turns.iter().position(|t| t.id == *target_turn_id) {
                    let start = if *to_before { pos } else { pos + 1 };
                    for t in self.turns.iter_mut().skip(start) {
                        t.rolled_back = true;
                    }
                }
            }
            Event::ProjectAdded { .. }
            | Event::AccountAdded { .. }
            | Event::AccountChecked { .. }
            | Event::AccountAssigned { .. }
            | Event::DomainSet { .. }
            | Event::ThreadCreated { .. }
            | Event::ThreadModeSet { .. }
            | Event::SessionBound { .. }
            | Event::ThreadRenamed { .. }
            | Event::ThreadPinned { .. }
            | Event::ThreadArchived { .. }
            | Event::ThreadDeleted { .. }
            | Event::ReviewCancelled { .. } => {}
        }
    }
}
