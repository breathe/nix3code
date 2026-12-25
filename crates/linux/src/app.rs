//! Elm-architecture (`update` / `view` / `subscription`) Linux client for nix3code.
//!
//! Works in two modes with zero UI branching:
//! - **Live mode** (`App::new(hub)`): subscribes to [`nc_client::Hub::changes`] and dispatches
//!   every action asynchronously over the tailnet.
//! - **Pure offline mode** (`App::from_views(...)`): renders static [`nc_client::view`] structs
//!   for `iced_test::Simulator` headless tests and previews without a live server.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use iced::widget::{
    Column, Row, Space, button, column, container, row, scrollable, text, text_editor, text_input,
};
use iced::{Background, Border, Color, Element, Font, Length, Subscription, Task, keyboard};
use nc_client::view::{
    ConnectionState, DeclaredHostsView, EvidenceOverviewPanel, EvidenceSectionPanel, FileDiffView,
    HostView, LoginChallenge, NewThread, SharedThreadView, ShellView, SlashAction,
    TerminalInfoView, TerminalView, ThreadState, parse_slash_command, slash_commands,
};
use nc_client::{Hub, HubChange, PendingEnrollment};

use crate::evidence::view_evidence_panel;
use crate::measure::MeasureHeight;
use crate::render::{view_item_card, view_pending_requests, view_queued_strip, view_turn_footer};
use crate::selection::{DocPos, TimelineSelection, format_item_for_copy};
use crate::terminal::view_terminal_drawer;
use crate::virtual_list::{ITEM_GAP, VirtualTimeline};

/// Modal sheet state.
#[derive(Debug, Clone, Default)]
pub enum Modal {
    #[default]
    None,
    EnrollHost {
        address: String,
        label: String,
        code: Option<String>,
        status: Option<String>,
    },
    NewThread {
        host_id: String,
        path: String,
        account_id: String,
        model: String,
        permission_mode: String,
        worktree: bool,
        prompt: String,
    },
    Accounts {
        host_id: String,
        provider: String,
        label: String,
        signing_in_account_id: Option<String>,
        challenge: Option<LoginChallenge>,
        code_draft: String,
        status: Option<String>,
        busy: bool,
    },
}

/// Every UI and core event handled by the Linux app.
#[derive(Debug, Clone)]
pub enum Message {
    // Core hub notifications & command results
    HubChanged(HubChange),
    CommandDone(Result<String, String>),
    ThreadStarted(Result<String, String>),
    TurnDiffLoaded {
        turn_id: String,
        result: Result<Vec<FileDiffView>, String>,
    },
    TerminalsListed(Result<Vec<TerminalInfoView>, String>),
    TerminalOpened(Result<TerminalView, String>),
    FileSearchResults(Result<Vec<String>, String>),
    EnrollStarted(Result<String, String>),
    EnrollFinished(Result<(), String>),

    // Sidebar & thread navigation
    FilterChanged(String),
    ToggleShowArchived,
    SelectThread(String),
    TogglePinThread(String, bool),
    ArchiveThread(String, bool),
    RenameDraftChanged(String),
    CommitRename,
    SetPermissionMode(String),
    InterruptTurn,
    ToggleTurnDiff(String),
    RollbackTurn(String),

    // Virtualized timeline & cross-message character selection
    TimelineScrolled(scrollable::Viewport),
    ItemMeasured(usize, f32),
    JumpToBottom,
    ToggleExpand(String),
    TextDragStart {
        pos: DocPos,
        extend: bool,
    },
    TextDragMove(DocPos),
    TextDragEnd,
    SelectItem {
        idx: usize,
        extend: bool,
    },
    MoveFocus {
        delta: isize,
        extend: bool,
    },
    CopySelection,
    CopySingleItem(usize),
    CopyText(String),
    ClearSelection,

    // Interactive requests & queued messages
    AllowRequest(String),
    DenyRequest(String),
    SelectQuestionOption {
        request_id: String,
        question: String,
        answer: String,
    },
    SubmitQuestionAnswers(String),
    SecretDraftChanged(String, String),
    SubmitSecret(String),
    OverrideGuardianDenial(String),
    WithdrawQueued(String),

    // Multiline composer, attachments & slash/@ helpers
    ComposerAction(text_editor::Action),
    AttachmentPathChanged(String),
    AddAttachment,
    RemoveAttachment(usize),
    SubmitComposer,
    ApplySlashCommand(String),
    InsertFileMention(String),

    // Terminal drawer
    ToggleTerminalDrawer,
    OpenTerminal,
    SelectTerminal(String),
    TerminalInputChanged(String),
    TerminalSendLine(String),
    TerminalCtrlC(String),
    CloseTerminal(String),

    // Modals (Enroll Host / New Thread)
    OpenEnrollModal,
    EnrollDeclaredHost(String),
    EnrollAddressChanged(String),
    EnrollLabelChanged(String),
    SubmitEnroll,
    ForgetHost(String),
    OpenNewThreadModal,
    NewThreadHostChanged(String),
    NewThreadPathChanged(String),
    NewThreadAccountChanged(String),
    NewThreadModelChanged(String),
    NewThreadModeChanged(String),
    NewThreadWorktreeToggled(bool),
    NewThreadPromptChanged(String),
    SubmitNewThread,
    OpenAccountsModal,
    AccountsHostChanged(String),
    AccountsProviderChanged(String),
    AccountsLabelChanged(String),
    SubmitAddAccount,
    AccountAdded(Result<(String, String), String>),
    StartAccountSignIn {
        host_id: String,
        account_id: String,
    },
    AccountSignInStarted(Result<LoginChallenge, String>),
    AccountSignInCodeChanged(String),
    FinishAccountSignIn,
    AccountSignInFinished(Result<bool, String>),
    CloseModal,

    // Global keyboard/modifier shortcut hooks
    KeyPressed(keyboard::Key, keyboard::Modifiers),
    ModifiersChanged(keyboard::Modifiers),

    // Single-host Provable Evidence panel
    ToggleEvidencePanel,
    SelectEvidenceHost(String),
    RefreshEvidenceOverview,
    EvidenceOverviewLoaded {
        seq: u64,
        host_id: String,
        result: Result<EvidenceOverviewPanel, String>,
    },
    LoadEvidenceChange {
        host_id: String,
        folder: String,
        target: Option<String>,
    },
    EvidenceChangeLoaded {
        seq: u64,
        host_id: String,
        result: Result<EvidenceSectionPanel, String>,
    },
    LoadEvidenceDetail {
        host_id: String,
        folder: String,
        target: String,
    },
    EvidenceDetailLoaded {
        seq: u64,
        host_id: String,
        result: Result<EvidenceSectionPanel, String>,
    },
}

pub struct App {
    hub: Option<Arc<Hub>>,
    pending_enrollment: Arc<Mutex<Option<PendingEnrollment>>>,

    pub hosts: Vec<HostView>,
    pub declared_hosts: DeclaredHostsView,
    pub shell: Option<ShellView>,
    pub selected_thread_id: Option<String>,
    pub thread: Option<SharedThreadView>,

    pub filter: String,
    pub show_archived: bool,
    pub rename_draft: String,
    pub status_banner: Option<String>,

    pub timeline: VirtualTimeline,
    pub selection: TimelineSelection,
    pub shift_held: bool,
    pub expanded_items: HashSet<String>,
    pub turn_diffs: HashMap<String, Vec<FileDiffView>>,

    pub secret_drafts: HashMap<String, String>,
    pub question_answers: HashMap<(String, String), String>,

    pub composer: text_editor::Content,
    pub attachment_path_draft: String,
    pub pending_attachments: Vec<nc_client::view::AttachmentInput>,
    pub mention_suggestions: Vec<String>,
    pub submitted_messages: Vec<String>,
    pub overridden_guardian_items: Vec<String>,
    pub last_copied: Option<String>,

    pub terminal_drawer_open: bool,
    pub terminals: Vec<TerminalInfoView>,
    pub active_terminal_id: Option<String>,
    pub active_terminal: Option<TerminalView>,
    pub terminal_input: String,

    pub modal: Modal,
    pub evidence_open: bool,
    pub evidence_host_id: Option<String>,
    pub evidence_overview: Option<EvidenceOverviewPanel>,
    pub evidence_change: Option<EvidenceSectionPanel>,
    pub evidence_detail: Option<EvidenceSectionPanel>,
    pub evidence_loading: bool,
    pub evidence_error: Option<String>,
    pub evidence_overview_seq: u64,
    pub evidence_change_seq: u64,
    pub evidence_detail_seq: u64,
    scroll_id: iced::widget::Id,
}

impl App {
    /// Live mode wired to a real [`Hub`].
    pub fn new(hub: Arc<Hub>) -> (Self, Task<Message>) {
        let hosts = hub.hosts();
        let shell = hub.shell();
        let first_thread = shell
            .as_ref()
            .and_then(|s| s.threads.iter().find(|t| !t.archived))
            .map(|t| t.id.clone());
        let mut app = Self::from_views(hosts, shell, None);
        app.declared_hosts = hub.declared_hosts();
        app.hub = Some(hub);
        let task = match first_thread {
            Some(id) => app.update(Message::SelectThread(id)),
            None => Task::none(),
        };
        (app, task)
    }

    /// Pure offline constructor for headless `iced_test::Simulator` tests and previews.
    pub fn from_views(
        hosts: Vec<HostView>,
        shell: Option<ShellView>,
        thread: Option<SharedThreadView>,
    ) -> Self {
        let selected_thread_id = thread.as_ref().map(|t| t.id.clone());
        let rename_draft = thread.as_ref().map(|t| t.title.clone()).unwrap_or_default();
        let mut timeline = VirtualTimeline::default();
        let expanded_items = HashSet::new();
        if let Some(t) = &thread {
            timeline.sync_items(&t.items, &expanded_items, timeline.content_width);
            timeline.jump_to_bottom();
        }
        Self {
            hub: None,
            pending_enrollment: Arc::new(Mutex::new(None)),
            hosts,
            declared_hosts: DeclaredHostsView::default(),
            shell,
            selected_thread_id,
            thread,
            filter: String::new(),
            show_archived: false,
            rename_draft,
            status_banner: None,
            timeline,
            selection: TimelineSelection::default(),
            shift_held: false,
            expanded_items,
            turn_diffs: HashMap::new(),
            secret_drafts: HashMap::new(),
            question_answers: HashMap::new(),
            composer: text_editor::Content::new(),
            attachment_path_draft: String::new(),
            pending_attachments: Vec::new(),
            mention_suggestions: Vec::new(),
            submitted_messages: Vec::new(),
            overridden_guardian_items: Vec::new(),
            last_copied: None,
            terminal_drawer_open: false,
            terminals: Vec::new(),
            active_terminal_id: None,
            active_terminal: None,
            terminal_input: String::new(),
            modal: Modal::None,
            evidence_open: false,
            evidence_host_id: None,
            evidence_overview: None,
            evidence_change: None,
            evidence_detail: None,
            evidence_loading: false,
            evidence_error: None,
            evidence_overview_seq: 0,
            evidence_change_seq: 0,
            evidence_detail_seq: 0,
            scroll_id: iced::widget::Id::new("timeline-scroll"),
        }
    }

    /// Replace the currently displayed thread view (used by both live `HubChange`s and tests).
    pub fn set_thread_view(&mut self, view: SharedThreadView) {
        let switched = self.selected_thread_id.as_deref() != Some(view.id.as_str());
        self.selected_thread_id = Some(view.id.clone());
        if switched {
            self.rename_draft = view.title.clone();
            self.expanded_items.clear();
            self.turn_diffs.clear();
            self.selection.clear();
            self.timeline.jump_to_bottom();
        }
        self.timeline.sync_items(
            &view.items,
            &self.expanded_items,
            self.timeline.content_width,
        );
        self.selection.clamp(&view.items, &self.expanded_items);
        self.thread = Some(view);
    }

    pub fn title(&self) -> String {
        match &self.thread {
            Some(t) => format!("{} — nix3code", t.title),
            None => "nix3code".into(),
        }
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let keys = keyboard::listen().filter_map(|event| match event {
            keyboard::Event::KeyPressed { key, modifiers, .. } => {
                Some(Message::KeyPressed(key, modifiers))
            }
            keyboard::Event::ModifiersChanged(mods) => Some(Message::ModifiersChanged(mods)),
            _ => None,
        });

        let Some(hub) = self.hub.clone() else {
            return keys;
        };

        let hub_sub = Subscription::run_with(HubSubKey(hub), hub_change_stream);

        Subscription::batch([keys, hub_sub])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::HubChanged(change) => self.handle_hub_change(change),
            Message::CommandDone(res) => {
                match res {
                    Ok(msg) if !msg.is_empty() => self.status_banner = Some(msg),
                    Ok(_) => {}
                    Err(e) => self.status_banner = Some(format!("Error: {e}")),
                }
                Task::none()
            }
            Message::ThreadStarted(res) => match res {
                Ok(id) => {
                    self.modal = Modal::None;
                    self.update(Message::SelectThread(id))
                }
                Err(e) => {
                    self.status_banner = Some(format!("Start thread failed: {e}"));
                    Task::none()
                }
            },
            Message::TurnDiffLoaded { turn_id, result } => {
                match result {
                    Ok(diffs) => {
                        self.turn_diffs.insert(turn_id, diffs);
                    }
                    Err(e) => self.status_banner = Some(format!("Diff error: {e}")),
                }
                Task::none()
            }
            Message::TerminalsListed(res) => {
                if let Ok(list) = res {
                    self.terminals = list;
                }
                Task::none()
            }
            Message::TerminalOpened(res) => match res {
                Ok(tv) => {
                    let id = tv.info.id.clone();
                    if !self.terminals.iter().any(|t| t.id == id) {
                        self.terminals.push(tv.info.clone());
                    }
                    self.active_terminal_id = Some(id);
                    self.active_terminal = Some(tv);
                    Task::none()
                }
                Err(e) => {
                    self.status_banner = Some(format!("Terminal error: {e}"));
                    Task::none()
                }
            },
            Message::FileSearchResults(res) => {
                self.mention_suggestions = res.unwrap_or_default();
                Task::none()
            }
            Message::EnrollStarted(res) => {
                match res {
                    Ok(code) => {
                        if let Modal::EnrollHost {
                            code: slot, status, ..
                        } = &mut self.modal
                        {
                            *slot = Some(code.clone());
                            *status = Some(format!(
                                "Run `nix3code devices approve {code}` on the server host…"
                            ));
                        }
                        let pending_slot = self.pending_enrollment.clone();
                        return Task::perform(
                            async move {
                                let pending = pending_slot.lock().unwrap().take();
                                match pending {
                                    Some(p) => p.wait().await.map_err(|e| e.to_string()),
                                    None => Err("enrollment handle missing".into()),
                                }
                            },
                            Message::EnrollFinished,
                        );
                    }
                    Err(e) => {
                        if let Modal::EnrollHost { status, .. } = &mut self.modal {
                            *status = Some(format!("Failed: {e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::EnrollFinished(res) => {
                match res {
                    Ok(()) => {
                        self.modal = Modal::None;
                        self.status_banner = Some("Host enrolled.".into());
                        if let Some(hub) = &self.hub {
                            self.hosts = hub.hosts();
                            self.shell = hub.shell();
                        }
                    }
                    Err(e) => {
                        if let Modal::EnrollHost { status, .. } = &mut self.modal {
                            *status = Some(format!("Enrollment failed: {e}"));
                        }
                    }
                }
                Task::none()
            }

            // Sidebar & thread navigation
            Message::FilterChanged(f) => {
                self.filter = f;
                Task::none()
            }
            Message::ToggleShowArchived => {
                self.show_archived = !self.show_archived;
                Task::none()
            }
            Message::SelectThread(id) => {
                self.evidence_open = false;
                let prev = self.selected_thread_id.replace(id.clone());
                self.expanded_items.clear();
                self.turn_diffs.clear();
                self.selection.clear();
                self.timeline.jump_to_bottom();
                if let Some(hub) = self.hub.clone() {
                    if let Some(view) = hub.thread_shared(&id) {
                        self.set_thread_view(view);
                    }
                    return Task::perform(
                        async move {
                            if let Some(old) = prev
                                && old != id
                            {
                                hub.close_thread(&old).await;
                            }
                            hub.open_thread(&id)
                                .await
                                .map(|()| String::new())
                                .map_err(|e| e.to_string())
                        },
                        Message::CommandDone,
                    );
                }
                Task::none()
            }
            Message::TogglePinThread(id, pinned) => {
                if let Some(t) = &mut self.thread
                    && t.id == id
                {
                    t.pinned = pinned;
                }
                if let Some(shell) = &mut self.shell
                    && let Some(row) = shell.threads.iter_mut().find(|r| r.id == id)
                {
                    row.pinned = pinned;
                }
                self.hub_task(move |hub| async move {
                    hub.pin_thread(&id, pinned).await.map(|()| String::new())
                })
            }
            Message::ArchiveThread(id, archived) => {
                if let Some(t) = &mut self.thread
                    && t.id == id
                {
                    t.archived = archived;
                }
                self.hub_task(move |hub| async move {
                    hub.archive_thread(&id, archived)
                        .await
                        .map(|()| String::new())
                })
            }
            Message::RenameDraftChanged(s) => {
                self.rename_draft = s;
                Task::none()
            }
            Message::CommitRename => {
                let title = self.rename_draft.trim().to_owned();
                let Some(id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                if title.is_empty() {
                    return Task::none();
                }
                if let Some(t) = &mut self.thread {
                    t.title = title.clone();
                }
                self.hub_task(move |hub| async move {
                    hub.rename_thread(&id, &title).await.map(|()| String::new())
                })
            }
            Message::SetPermissionMode(mode) => {
                let Some(id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                if let Some(t) = &mut self.thread {
                    t.info.permission_mode = mode.clone();
                }
                self.status_banner = Some(format!("Mode set to {mode}"));
                self.hub_task(move |hub| async move {
                    hub.set_thread_mode(&id, &mode)
                        .await
                        .map(|()| String::new())
                })
            }
            Message::InterruptTurn => {
                let Some(id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.status_banner = Some("Interrupt requested".into());
                self.hub_task(
                    move |hub| async move { hub.interrupt(&id).await.map(|()| String::new()) },
                )
            }
            Message::ToggleTurnDiff(turn_id) => {
                if self.turn_diffs.remove(&turn_id).is_some() {
                    return Task::none();
                }
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                let tid = turn_id.clone();
                Task::perform(
                    async move {
                        let result = hub
                            .turn_diff(&thread_id, &tid)
                            .await
                            .map_err(|e| e.to_string());
                        (tid, result)
                    },
                    |(turn_id, result)| Message::TurnDiffLoaded { turn_id, result },
                )
            }
            Message::RollbackTurn(turn_id) => {
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.rollback_turn(&thread_id, &turn_id, true)
                        .await
                        .map(|()| "Rolled back checkout to pre-turn snapshot.".into())
                })
            }

            // Virtualized timeline & cross-message selection
            Message::TimelineScrolled(vp) => {
                self.timeline
                    .set_scroll(vp.absolute_offset().y, vp.bounds().height);
                Task::none()
            }
            Message::ItemMeasured(idx, actual_height) => {
                let prev_y = self.timeline.scroll_y;
                if self.timeline.set_measured_height(idx, actual_height)
                    && (self.timeline.scroll_y - prev_y).abs() > 0.5
                {
                    return self.sync_scroll_widget();
                }
                Task::none()
            }
            Message::JumpToBottom => {
                self.timeline.jump_to_bottom();
                self.sync_scroll_widget()
            }
            Message::ToggleExpand(item_id) => {
                if !self.expanded_items.remove(&item_id) {
                    self.expanded_items.insert(item_id);
                }
                if let Some(t) = &self.thread {
                    self.timeline.sync_items(
                        &t.items,
                        &self.expanded_items,
                        self.timeline.content_width,
                    );
                }
                Task::none()
            }
            Message::TextDragStart { pos, extend } => {
                self.selection.start_drag(pos, extend || self.shift_held);
                Task::none()
            }
            Message::TextDragMove(pos) => {
                self.selection.update_drag(pos);
                Task::none()
            }
            Message::TextDragEnd => {
                self.selection.end_drag();
                Task::none()
            }
            Message::SelectItem { idx, extend } => {
                if let Some(t) = &self.thread {
                    if extend {
                        self.selection
                            .extend_to_item(idx, &t.items, &self.expanded_items);
                    } else {
                        self.selection
                            .select_item(idx, &t.items, &self.expanded_items);
                    }
                }
                Task::none()
            }
            Message::MoveFocus { delta, extend } => {
                if let Some(t) = &self.thread
                    && let Some(next) =
                        self.selection
                            .move_focus(delta, extend, &t.items, &self.expanded_items)
                {
                    self.timeline.scroll_to_index(next);
                    return self.sync_scroll_widget();
                }
                Task::none()
            }
            Message::CopySelection => {
                if let Some(t) = &self.thread {
                    let copied = self.selection.selected_text(&t.items, &self.expanded_items);
                    if !copied.is_empty() {
                        self.last_copied = Some(copied.clone());
                        self.status_banner = Some(format!(
                            "Copied {} item(s) to clipboard",
                            self.selection.selected_item_count()
                        ));
                        return iced::clipboard::write(copied);
                    }
                }
                Task::none()
            }
            Message::CopySingleItem(idx) => {
                if let Some(item) = self.thread.as_ref().and_then(|t| t.items.get(idx)) {
                    let copied = format_item_for_copy(item);
                    self.last_copied = Some(copied.clone());
                    self.status_banner = Some("Copied message to clipboard".into());
                    return iced::clipboard::write(copied);
                }
                Task::none()
            }
            Message::CopyText(s) => {
                self.last_copied = Some(s.clone());
                self.status_banner = Some("Copied to clipboard".into());
                iced::clipboard::write(s)
            }
            Message::ClearSelection => {
                self.selection.clear();
                Task::none()
            }

            // Interactive requests & queued messages
            Message::AllowRequest(request_id) => {
                self.mark_request_locally(&request_id, nc_client::view::RequestState::Allowed);
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.respond(&thread_id, &request_id, true)
                        .await
                        .map(|()| String::new())
                })
            }
            Message::DenyRequest(request_id) => {
                self.secret_drafts.remove(&request_id);
                self.mark_request_locally(&request_id, nc_client::view::RequestState::Denied);
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.respond(&thread_id, &request_id, false)
                        .await
                        .map(|()| String::new())
                })
            }
            Message::SelectQuestionOption {
                request_id,
                question,
                answer,
            } => {
                self.question_answers.insert((request_id, question), answer);
                Task::none()
            }
            Message::SubmitQuestionAnswers(request_id) => {
                let answers: HashMap<String, String> = self
                    .question_answers
                    .iter()
                    .filter(|((rid, _), _)| rid == &request_id)
                    .map(|((_, q), a)| (q.clone(), a.clone()))
                    .collect();
                self.mark_request_locally(&request_id, nc_client::view::RequestState::Allowed);
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.respond_questions(&thread_id, &request_id, answers)
                        .await
                        .map(|()| String::new())
                })
            }
            Message::SecretDraftChanged(request_id, value) => {
                self.secret_drafts.insert(request_id, value);
                Task::none()
            }
            Message::SubmitSecret(request_id) => {
                let secret = self.secret_drafts.remove(&request_id).unwrap_or_default();
                if secret.is_empty() {
                    return Task::none();
                }
                self.mark_request_locally(&request_id, nc_client::view::RequestState::Allowed);
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.respond_secret(&thread_id, &request_id, Some(&secret))
                        .await
                        .map(|()| "Secret delivered in memory.".into())
                })
            }
            Message::OverrideGuardianDenial(item_id) => {
                self.overridden_guardian_items.push(item_id.clone());
                if let Some(t) = &mut self.thread
                    && let Some(slot) = t.items.iter_mut().find(|i| i.id == item_id)
                {
                    let mut updated = (**slot).clone();
                    updated.is_error = false;
                    updated.can_override_guardian = false;
                    updated.result = Some("Overridden by user".into());
                    *slot = Arc::new(updated);
                }
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.override_guardian_denial(&thread_id, &item_id)
                        .await
                        .map(|()| "Guardian denial overridden.".into())
                })
            }
            Message::WithdrawQueued(message_id) => {
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    hub.unqueue(&thread_id, &message_id)
                        .await
                        .map(|()| String::new())
                })
            }

            // Composer & slash / @-mention helpers
            Message::ComposerAction(action) => {
                self.composer.perform(action);
                let text = self.composer.text();
                if let Some(query) = extract_at_query(&text)
                    && let (Some(hub), Some(t)) = (self.hub.clone(), self.thread.as_ref())
                {
                    let host_id = t.info.host_id.clone();
                    let path = t.info.project_path.clone();
                    let q = query.to_owned();
                    return Task::perform(
                        async move {
                            hub.search_files(&host_id, &path, &q, Some(8))
                                .await
                                .map_err(|e| e.to_string())
                        },
                        Message::FileSearchResults,
                    );
                } else {
                    self.mention_suggestions.clear();
                }
                Task::none()
            }
            Message::ApplySlashCommand(cmd) => {
                self.composer = text_editor::Content::with_text(&cmd);
                Task::none()
            }
            Message::InsertFileMention(path) => {
                let current = self.composer.text();
                let updated = replace_at_query(&current, &path);
                self.composer = text_editor::Content::with_text(&updated);
                self.mention_suggestions.clear();
                Task::none()
            }
            Message::AttachmentPathChanged(p) => {
                self.attachment_path_draft = p;
                Task::none()
            }
            Message::AddAttachment => {
                let raw = self.attachment_path_draft.trim().to_owned();
                if raw.is_empty() {
                    return Task::none();
                }
                if self.pending_attachments.len() >= 8 {
                    self.status_banner = Some("Maximum 8 attachments per message.".into());
                    return Task::none();
                }
                let path = std::path::PathBuf::from(&raw);
                match std::fs::read(&path) {
                    Ok(bytes) if bytes.len() <= 10 * 1024 * 1024 => {
                        use base64::Engine as _;
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("attachment")
                            .to_owned();
                        let mime_type = guess_mime(&name).to_owned();
                        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        self.pending_attachments
                            .push(nc_client::view::AttachmentInput {
                                name,
                                mime_type,
                                data_b64,
                            });
                        self.attachment_path_draft.clear();
                    }
                    Ok(_) => {
                        self.status_banner = Some("Attachment exceeds 10 MiB limit.".into());
                    }
                    Err(e) => {
                        self.status_banner = Some(format!("Cannot attach {raw}: {e}"));
                    }
                }
                Task::none()
            }
            Message::RemoveAttachment(idx) => {
                if idx < self.pending_attachments.len() {
                    self.pending_attachments.remove(idx);
                }
                Task::none()
            }
            Message::SubmitComposer => {
                let body = self.composer.text().trim().to_owned();
                let attachments = std::mem::take(&mut self.pending_attachments);
                if body.is_empty() && attachments.is_empty() {
                    return Task::none();
                }
                self.composer = text_editor::Content::new();
                self.mention_suggestions.clear();

                // First check shared Rust slash commands (`/plan`, `/pin`, `/terminal`, ...).
                if attachments.is_empty()
                    && let Some(action) = parse_slash_command(&body)
                {
                    return self.dispatch_slash_action(action);
                }

                let recorded = if attachments.is_empty() {
                    body.clone()
                } else {
                    let names: Vec<&str> = attachments.iter().map(|a| a.name.as_str()).collect();
                    format!("{body} [attachments: {}]", names.join(", "))
                };
                self.submitted_messages.push(recorded);
                let Some(thread_id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.hub_task(move |hub| async move {
                    if attachments.is_empty() {
                        hub.send(&thread_id, &body).await.map(|_| String::new())
                    } else {
                        hub.send_with_attachments(&thread_id, &body, &attachments)
                            .await
                            .map(|_| String::new())
                    }
                })
            }

            // Terminal drawer
            Message::ToggleTerminalDrawer => {
                self.terminal_drawer_open = !self.terminal_drawer_open;
                if self.terminal_drawer_open
                    && let (Some(hub), Some(t)) = (self.hub.clone(), self.thread.as_ref())
                {
                    let host_id = t.info.host_id.clone();
                    let tid = Some(t.id.clone());
                    return Task::perform(
                        async move {
                            hub.list_terminals(&host_id, tid.as_deref())
                                .await
                                .map_err(|e| e.to_string())
                        },
                        Message::TerminalsListed,
                    );
                }
                Task::none()
            }
            Message::OpenTerminal => {
                self.terminal_drawer_open = true;
                let (Some(hub), Some(t)) = (self.hub.clone(), self.thread.as_ref()) else {
                    return Task::none();
                };
                let thread_id = t.id.clone();
                Task::perform(
                    async move {
                        hub.open_terminal_for_thread(&thread_id, 100, 28)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    Message::TerminalOpened,
                )
            }
            Message::SelectTerminal(id) => {
                self.active_terminal_id = Some(id.clone());
                if let Some(hub) = &self.hub {
                    self.active_terminal = hub.terminal(&id);
                }
                Task::none()
            }
            Message::TerminalInputChanged(s) => {
                self.terminal_input = s;
                Task::none()
            }
            Message::TerminalSendLine(term_id) => {
                let mut line = std::mem::take(&mut self.terminal_input);
                line.push('\r');
                self.hub_task(move |hub| async move {
                    hub.terminal_input(&term_id, line.as_bytes())
                        .await
                        .map(|()| String::new())
                })
            }
            Message::TerminalCtrlC(term_id) => self.hub_task(move |hub| async move {
                hub.terminal_input(&term_id, b"\x03")
                    .await
                    .map(|()| String::new())
            }),
            Message::CloseTerminal(term_id) => {
                self.terminals.retain(|t| t.id != term_id);
                if self.active_terminal_id.as_deref() == Some(term_id.as_str()) {
                    self.active_terminal_id = None;
                    self.active_terminal = None;
                }
                self.hub_task(move |hub| async move {
                    hub.close_terminal(&term_id).await.map(|()| String::new())
                })
            }

            // Modals
            Message::OpenEnrollModal => {
                self.modal = Modal::EnrollHost {
                    address: "127.0.0.1:7341".into(),
                    label: hostname_fallback(),
                    code: None,
                    status: None,
                };
                Task::none()
            }
            Message::EnrollDeclaredHost(address) => {
                self.modal = Modal::EnrollHost {
                    address,
                    label: hostname_fallback(),
                    code: None,
                    status: Some("Starting enrollment…".into()),
                };
                self.update(Message::SubmitEnroll)
            }
            Message::EnrollAddressChanged(v) => {
                if let Modal::EnrollHost { address, .. } = &mut self.modal {
                    *address = v;
                }
                Task::none()
            }
            Message::EnrollLabelChanged(v) => {
                if let Modal::EnrollHost { label, .. } = &mut self.modal {
                    *label = v;
                }
                Task::none()
            }
            Message::SubmitEnroll => {
                let (address, label) = match &self.modal {
                    Modal::EnrollHost { address, label, .. } => (address.clone(), label.clone()),
                    _ => return Task::none(),
                };
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                let slot = self.pending_enrollment.clone();
                Task::perform(
                    async move {
                        let pending = hub
                            .enroll(&address, &label)
                            .await
                            .map_err(|e| e.to_string())?;
                        let code = pending.code().to_owned();
                        *slot.lock().unwrap() = Some(pending);
                        Ok(code)
                    },
                    Message::EnrollStarted,
                )
            }
            Message::ForgetHost(host_id) => {
                if let Some(hub) = &self.hub {
                    hub.forget_host(&host_id);
                    self.hosts = hub.hosts();
                    self.shell = hub.shell();
                }
                Task::none()
            }
            Message::OpenNewThreadModal => {
                let host_id = self.hosts.first().map(|h| h.id.clone()).unwrap_or_default();
                let path = self
                    .shell
                    .as_ref()
                    .and_then(|s| s.projects.iter().find(|p| p.host_id == host_id))
                    .map(|p| p.path.clone())
                    .unwrap_or_default();
                let account_id = String::new();
                let model = String::new();
                self.modal = Modal::NewThread {
                    host_id,
                    path,
                    account_id,
                    model,
                    permission_mode: "default".into(),
                    worktree: false,
                    prompt: String::new(),
                };
                Task::none()
            }
            Message::NewThreadHostChanged(v) => {
                if let Modal::NewThread {
                    host_id,
                    path,
                    account_id,
                    model,
                    ..
                } = &mut self.modal
                {
                    *host_id = v;
                    path.clear();
                    account_id.clear();
                    model.clear();
                }
                Task::none()
            }
            Message::NewThreadPathChanged(v) => {
                if let Modal::NewThread {
                    path,
                    account_id,
                    model,
                    ..
                } = &mut self.modal
                {
                    *path = v;
                    account_id.clear();
                    model.clear();
                }
                Task::none()
            }
            Message::NewThreadAccountChanged(v) => {
                if let Modal::NewThread {
                    host_id,
                    path,
                    account_id,
                    model,
                    ..
                } = &mut self.modal
                    && let Some(acct) = self.shell.as_ref().and_then(|s| {
                        s.eligible_accounts(host_id, path, &[])
                            .into_iter()
                            .find(|a| a.id == v && a.signed_in)
                    })
                {
                    *account_id = v;
                    *model = self
                        .hosts
                        .iter()
                        .find(|h| h.id == *host_id)
                        .and_then(|h| h.catalog.as_ref())
                        .and_then(|c| c.providers.iter().find(|p| p.kind == acct.provider))
                        .map(|p| p.default_model.clone())
                        .unwrap_or_default();
                }
                Task::none()
            }
            Message::NewThreadModelChanged(v) => {
                if let Modal::NewThread { model, .. } = &mut self.modal {
                    *model = v;
                }
                Task::none()
            }
            Message::NewThreadModeChanged(v) => {
                if let Modal::NewThread {
                    permission_mode, ..
                } = &mut self.modal
                {
                    *permission_mode = v;
                }
                Task::none()
            }
            Message::NewThreadWorktreeToggled(v) => {
                if let Modal::NewThread { worktree, .. } = &mut self.modal {
                    *worktree = v;
                }
                Task::none()
            }
            Message::NewThreadPromptChanged(v) => {
                if let Modal::NewThread { prompt, .. } = &mut self.modal {
                    *prompt = v;
                }
                Task::none()
            }
            Message::SubmitNewThread => {
                let req = match &self.modal {
                    Modal::NewThread {
                        host_id,
                        path,
                        account_id,
                        model,
                        permission_mode,
                        worktree,
                        prompt,
                    } => NewThread {
                        host_id: host_id.clone(),
                        path: path.clone(),
                        add_dirs: vec![],
                        account_id: account_id.clone(),
                        model: model.clone(),
                        text: prompt.clone(),
                        worktree: *worktree,
                        permission_mode: permission_mode.clone(),
                    },
                    _ => return Task::none(),
                };
                if !self.shell.as_ref().is_some_and(|s| {
                    s.eligible_accounts(&req.host_id, &req.path, &[])
                        .iter()
                        .any(|a| a.id == req.account_id && a.signed_in)
                }) {
                    return Task::none();
                }
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move { hub.start_thread(&req).await.map_err(|e| e.to_string()) },
                    Message::ThreadStarted,
                )
            }
            Message::OpenAccountsModal => {
                let host_id = self
                    .thread
                    .as_ref()
                    .map(|t| t.info.host_id.clone())
                    .or_else(|| self.hosts.first().map(|h| h.id.clone()))
                    .unwrap_or_default();
                let provider = self
                    .hosts
                    .iter()
                    .find(|h| h.id == host_id)
                    .and_then(|h| h.catalog.as_ref())
                    .and_then(|c| c.providers.first())
                    .map(|p| p.kind.clone())
                    .unwrap_or_else(|| "claude".into());
                self.modal = Modal::Accounts {
                    host_id,
                    provider,
                    label: String::new(),
                    signing_in_account_id: None,
                    challenge: None,
                    code_draft: String::new(),
                    status: None,
                    busy: false,
                };
                Task::none()
            }
            Message::AccountsHostChanged(id) => {
                if let Modal::Accounts {
                    host_id,
                    signing_in_account_id,
                    challenge,
                    code_draft,
                    status,
                    ..
                } = &mut self.modal
                {
                    *host_id = id;
                    *signing_in_account_id = None;
                    *challenge = None;
                    code_draft.clear();
                    *status = None;
                }
                Task::none()
            }
            Message::AccountsProviderChanged(p) => {
                if let Modal::Accounts { provider, .. } = &mut self.modal {
                    *provider = p;
                }
                Task::none()
            }
            Message::AccountsLabelChanged(l) => {
                if let Modal::Accounts { label, .. } = &mut self.modal {
                    *label = l;
                }
                Task::none()
            }
            Message::SubmitAddAccount => {
                let (host_id, provider, label) = match &mut self.modal {
                    Modal::Accounts {
                        host_id,
                        provider,
                        label,
                        status,
                        busy,
                        ..
                    } => {
                        let trimmed = label.trim().to_owned();
                        if trimmed.is_empty() {
                            *status = Some("Enter a name for this login.".into());
                            return Task::none();
                        }
                        *busy = true;
                        *status = Some("Creating isolated login…".into());
                        (host_id.clone(), provider.clone(), trimmed)
                    }
                    _ => return Task::none(),
                };
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        let id = hub
                            .add_account(&host_id, &provider, &label, None)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok((host_id, id))
                    },
                    Message::AccountAdded,
                )
            }
            Message::AccountAdded(res) => match res {
                Ok((host_id, account_id)) => {
                    if let Some(hub) = &self.hub {
                        self.shell = hub.shell();
                    }
                    self.update(Message::StartAccountSignIn {
                        host_id,
                        account_id,
                    })
                }
                Err(e) => {
                    if let Modal::Accounts { status, busy, .. } = &mut self.modal {
                        *busy = false;
                        *status = Some(format!("Add login failed: {e}"));
                    }
                    Task::none()
                }
            },
            Message::StartAccountSignIn {
                host_id,
                account_id,
            } => {
                if let Modal::Accounts {
                    signing_in_account_id,
                    challenge,
                    code_draft,
                    status,
                    busy,
                    ..
                } = &mut self.modal
                {
                    *signing_in_account_id = Some(account_id.clone());
                    *challenge = None;
                    code_draft.clear();
                    *busy = true;
                    *status = Some("Starting sign-in on host…".into());
                }
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        hub.start_sign_in(&host_id, &account_id)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    Message::AccountSignInStarted,
                )
            }
            Message::AccountSignInStarted(res) => {
                if let Modal::Accounts {
                    challenge,
                    status,
                    busy,
                    ..
                } = &mut self.modal
                {
                    *busy = false;
                    match res {
                        Ok(ch) => {
                            *challenge = Some(ch);
                            *status = None;
                        }
                        Err(e) => {
                            *challenge = None;
                            *status = Some(format!("Sign-in failed to start: {e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::AccountSignInCodeChanged(c) => {
                if let Modal::Accounts { code_draft, .. } = &mut self.modal {
                    *code_draft = c;
                }
                Task::none()
            }
            Message::FinishAccountSignIn => {
                let (host_id, account_id, code) = match &mut self.modal {
                    Modal::Accounts {
                        host_id,
                        signing_in_account_id: Some(account_id),
                        challenge: Some(ch),
                        code_draft,
                        status,
                        busy,
                        ..
                    } => {
                        let code = if ch.user_code.is_some() {
                            String::new()
                        } else {
                            code_draft.trim().to_owned()
                        };
                        if ch.user_code.is_none() && code.is_empty() {
                            *status = Some("Paste the code from the sign-in page.".into());
                            return Task::none();
                        }
                        *busy = true;
                        *status = Some("Completing sign-in…".into());
                        (host_id.clone(), account_id.clone(), code)
                    }
                    _ => return Task::none(),
                };
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        hub.finish_sign_in(&host_id, &account_id, &code)
                            .await
                            .map_err(|e| e.to_string())
                    },
                    Message::AccountSignInFinished,
                )
            }
            Message::AccountSignInFinished(res) => {
                if let Some(hub) = &self.hub {
                    self.shell = hub.shell();
                }
                if let Modal::Accounts {
                    signing_in_account_id,
                    challenge,
                    code_draft,
                    status,
                    busy,
                    label,
                    ..
                } = &mut self.modal
                {
                    *busy = false;
                    match res {
                        Ok(true) => {
                            *signing_in_account_id = None;
                            *challenge = None;
                            code_draft.clear();
                            label.clear();
                            *status = Some("Signed in!".into());
                        }
                        Ok(false) => {
                            *challenge = None;
                            *status = Some(
                                "Provider did not complete sign-in yet. Click Sign in to try again."
                                    .into(),
                            );
                        }
                        Err(e) => {
                            *challenge = None;
                            *status = Some(format!("Sign-in failed: {e}"));
                        }
                    }
                }
                Task::none()
            }
            Message::CloseModal => {
                self.modal = Modal::None;
                Task::none()
            }

            // Global shortcuts
            Message::ModifiersChanged(mods) => {
                self.shift_held = mods.shift();
                Task::none()
            }
            Message::KeyPressed(key, modifiers) => {
                self.shift_held = modifiers.shift();
                match key.as_ref() {
                    keyboard::Key::Character("c")
                        if modifiers.command() && !self.selection.is_empty() =>
                    {
                        return self.update(Message::CopySelection);
                    }
                    keyboard::Key::Named(keyboard::key::Named::Escape) => {
                        if !matches!(self.modal, Modal::None) {
                            self.modal = Modal::None;
                        } else if !self.selection.is_empty() {
                            self.selection.clear();
                        }
                    }
                    _ => {}
                }
                Task::none()
            }

            // Single-host Provable Evidence panel
            Message::ToggleEvidencePanel => {
                self.evidence_open = !self.evidence_open;
                if self.evidence_open {
                    if self.evidence_host_id.is_none() {
                        self.evidence_host_id = self
                            .thread
                            .as_ref()
                            .map(|t| t.info.host_id.clone())
                            .or_else(|| self.hosts.first().map(|h| h.id.clone()));
                    }
                    if self.evidence_overview.is_none() && self.hub.is_some() {
                        return self.update(Message::RefreshEvidenceOverview);
                    }
                }
                Task::none()
            }
            Message::SelectEvidenceHost(host_id) => {
                self.evidence_host_id = Some(host_id);
                self.evidence_overview_seq = self.evidence_overview_seq.wrapping_add(1);
                self.evidence_change_seq = self.evidence_change_seq.wrapping_add(1);
                self.evidence_detail_seq = self.evidence_detail_seq.wrapping_add(1);
                self.evidence_overview = None;
                self.evidence_change = None;
                self.evidence_detail = None;
                self.evidence_loading = false;
                self.evidence_error = None;
                if self.hub.is_some() {
                    return self.update(Message::RefreshEvidenceOverview);
                }
                Task::none()
            }
            Message::RefreshEvidenceOverview => {
                let Some(host_id) = self
                    .evidence_host_id
                    .clone()
                    .or_else(|| self.hosts.first().map(|h| h.id.clone()))
                else {
                    self.evidence_error = Some("No host connected.".into());
                    return Task::none();
                };
                self.evidence_host_id = Some(host_id.clone());
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                self.evidence_overview_seq = self.evidence_overview_seq.wrapping_add(1);
                let seq = self.evidence_overview_seq;
                self.evidence_loading = true;
                self.evidence_error = None;
                Task::perform(
                    async move {
                        let result = hub
                            .evidence_overview(&host_id)
                            .await
                            .map_err(|e| e.to_string());
                        (seq, host_id, result)
                    },
                    |(seq, host_id, result)| Message::EvidenceOverviewLoaded {
                        seq,
                        host_id,
                        result,
                    },
                )
            }
            Message::EvidenceOverviewLoaded {
                seq,
                host_id,
                result,
            } => {
                if seq != self.evidence_overview_seq
                    || self.evidence_host_id.as_deref() != Some(host_id.as_str())
                {
                    return Task::none();
                }
                self.evidence_loading = false;
                match result {
                    Ok(ov) => {
                        self.evidence_overview = Some(ov);
                        self.evidence_error = None;
                    }
                    Err(e) => self.evidence_error = Some(e),
                }
                Task::none()
            }
            Message::LoadEvidenceChange {
                host_id,
                folder,
                target,
            } => {
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                self.evidence_change_seq = self.evidence_change_seq.wrapping_add(1);
                let seq = self.evidence_change_seq;
                self.evidence_loading = true;
                self.evidence_error = None;
                Task::perform(
                    async move {
                        let result = hub
                            .evidence_change(&host_id, &folder, target.as_deref())
                            .await
                            .map_err(|e| e.to_string());
                        (seq, host_id, result)
                    },
                    |(seq, host_id, result)| Message::EvidenceChangeLoaded {
                        seq,
                        host_id,
                        result,
                    },
                )
            }
            Message::EvidenceChangeLoaded {
                seq,
                host_id,
                result,
            } => {
                if seq != self.evidence_change_seq
                    || self.evidence_host_id.as_deref() != Some(host_id.as_str())
                {
                    return Task::none();
                }
                self.evidence_loading = false;
                match result {
                    Ok(ch) => {
                        self.evidence_change = Some(ch);
                        self.evidence_error = None;
                    }
                    Err(e) => self.evidence_error = Some(e),
                }
                Task::none()
            }
            Message::LoadEvidenceDetail {
                host_id,
                folder,
                target,
            } => {
                let Some(hub) = self.hub.clone() else {
                    return Task::none();
                };
                self.evidence_detail_seq = self.evidence_detail_seq.wrapping_add(1);
                let seq = self.evidence_detail_seq;
                self.evidence_loading = true;
                self.evidence_error = None;
                Task::perform(
                    async move {
                        let result = hub
                            .evidence_detail(&host_id, &folder, &target)
                            .await
                            .map_err(|e| e.to_string());
                        (seq, host_id, result)
                    },
                    |(seq, host_id, result)| Message::EvidenceDetailLoaded {
                        seq,
                        host_id,
                        result,
                    },
                )
            }
            Message::EvidenceDetailLoaded {
                seq,
                host_id,
                result,
            } => {
                if seq != self.evidence_detail_seq
                    || self.evidence_host_id.as_deref() != Some(host_id.as_str())
                {
                    return Task::none();
                }
                self.evidence_loading = false;
                match result {
                    Ok(ev) => {
                        self.evidence_detail = Some(ev);
                        self.evidence_error = None;
                    }
                    Err(e) => self.evidence_error = Some(e),
                }
                Task::none()
            }
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let sidebar = self.view_sidebar();
        let main_pane = self.view_main_pane();
        let base = row![sidebar, main_pane]
            .width(Length::Fill)
            .height(Length::Fill);

        if let Some(modal_el) = self.view_modal() {
            column![modal_el, base]
                .width(Length::Fill)
                .height(Length::Fill)
                .into()
        } else {
            base.into()
        }
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let mut header_row = Row::new().spacing(4).align_y(iced::Alignment::Center).push(
            text("nix3code")
                .size(15)
                .color(Color::from_rgb(0.92, 0.95, 1.0))
                .width(Length::Fill),
        );
        if !self.declared_hosts.managed {
            header_row = header_row.push(
                button(text("+ Host").size(10))
                    .on_press(Message::OpenEnrollModal)
                    .padding([3, 6]),
            );
        }
        header_row = header_row.push(
            button(text("+ Thread").size(10))
                .on_press(Message::OpenNewThreadModal)
                .padding([3, 6]),
        );
        let top_bar = column![
            header_row,
            row![
                button(text("Logins").size(10))
                    .on_press(Message::OpenAccountsModal)
                    .padding([3, 8])
                    .style(if matches!(self.modal, Modal::Accounts { .. }) {
                        button::primary
                    } else {
                        button::secondary
                    }),
                button(text("Evidence").size(10))
                    .on_press(Message::ToggleEvidencePanel)
                    .padding([3, 8])
                    .style(if self.evidence_open {
                        button::primary
                    } else {
                        button::secondary
                    }),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center),
        ]
        .spacing(4);

        let mut hosts_col = Column::new().spacing(4);
        for h in &self.hosts {
            let dot_color = match h.connection.state {
                ConnectionState::Online => Color::from_rgb(0.38, 0.86, 0.52),
                ConnectionState::Connecting => Color::from_rgb(0.95, 0.78, 0.35),
                ConnectionState::Offline => Color::from_rgb(0.55, 0.58, 0.64),
                ConnectionState::Refused => Color::from_rgb(0.92, 0.40, 0.40),
            };
            let mut host_row = row![
                text("●").size(10).color(dot_color),
                text(&h.name).size(12).width(Length::Fill),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center);
            if let Some(cat) = &h.catalog
                && !cat.confinement.is_empty()
            {
                let (label, color) = if cat.confinement == "unconfined" {
                    ("UNCONFINED", Color::from_rgb(0.96, 0.42, 0.42))
                } else {
                    (cat.confinement.as_str(), Color::from_rgb(0.56, 0.66, 0.78))
                };
                host_row = host_row.push(text(label).size(9).color(color));
            }
            hosts_col = hosts_col.push(host_row);
        }
        let enrolled_addrs: HashSet<&str> = self.hosts.iter().map(|h| h.address.as_str()).collect();
        for dh in &self.declared_hosts.hosts {
            if !enrolled_addrs.contains(dh.address.as_str()) {
                hosts_col = hosts_col.push(
                    row![
                        text("○").size(10).color(Color::from_rgb(0.55, 0.58, 0.64)),
                        text(&dh.name)
                            .size(12)
                            .color(Color::from_rgb(0.68, 0.72, 0.80))
                            .width(Length::Fill),
                        button(text("Enroll").size(10))
                            .on_press(Message::EnrollDeclaredHost(dh.address.clone()))
                            .padding([2, 6]),
                    ]
                    .spacing(6)
                    .align_y(iced::Alignment::Center),
                );
            }
        }
        if let Some(err) = &self.declared_hosts.error {
            hosts_col = hosts_col.push(text(err).size(10).color(Color::from_rgb(0.96, 0.48, 0.48)));
        }

        let filter_row = row![
            text_input("Filter threads…", &self.filter)
                .id("thread-filter")
                .on_input(Message::FilterChanged)
                .size(12)
                .width(Length::Fill),
            button(
                text(if self.show_archived {
                    "Arch ✓"
                } else {
                    "Arch"
                })
                .size(10)
            )
            .on_press(Message::ToggleShowArchived)
            .padding([4, 6]),
        ]
        .spacing(4);

        let q = self.filter.to_lowercase();
        let mut threads_col = Column::new().spacing(4);
        if let Some(shell) = &self.shell {
            for t in &shell.threads {
                if t.archived && !self.show_archived {
                    continue;
                }
                if !q.is_empty()
                    && !t.title.to_lowercase().contains(&q)
                    && !t.info.project_name.to_lowercase().contains(&q)
                {
                    continue;
                }
                let selected = self.selected_thread_id.as_deref() == Some(t.id.as_str());
                let badge = match t.state {
                    ThreadState::Running => " ●",
                    ThreadState::Waiting => " !",
                    ThreadState::Idle => "",
                };
                let pin_pfx = if t.pinned { "★ " } else { "" };
                let label = format!("{pin_pfx}{}{badge}", t.title);
                let sub = format!("{} · {}", t.info.host_name, t.info.project_name);
                let btn = button(
                    column![
                        text(label).size(12),
                        text(sub).size(10).color(Color::from_rgb(0.62, 0.66, 0.74)),
                    ]
                    .spacing(2),
                )
                .on_press(Message::SelectThread(t.id.clone()))
                .width(Length::Fill)
                .padding([6, 8])
                .style(if selected {
                    button::primary
                } else {
                    button::secondary
                });
                threads_col = threads_col.push(btn);
                for review in &t.reviews {
                    threads_col = threads_col.push(
                        button(text(&review.label).size(11))
                            .style(button::text)
                            .padding([4, 16])
                            .width(Length::Fill)
                            .on_press(Message::SelectThread(review.thread_id.clone())),
                    );
                }
            }
        }

        container(
            column![
                top_bar,
                hosts_col,
                filter_row,
                scrollable(threads_col).height(Length::Fill),
            ]
            .spacing(10),
        )
        .width(Length::Fixed(260.0))
        .height(Length::Fill)
        .padding(10)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.08, 0.09, 0.11))),
            border: Border {
                color: Color::from_rgb(0.18, 0.20, 0.25),
                width: 1.0,
                radius: 0.0.into(),
            },
            ..Default::default()
        })
        .into()
    }

    fn view_main_pane(&self) -> Element<'_, Message> {
        let mut col = Column::new().spacing(8).padding(10);

        if let Some(banner) = &self.status_banner {
            col = col.push(
                container(
                    text(banner)
                        .size(11)
                        .color(Color::from_rgb(0.86, 0.90, 0.98)),
                )
                .padding([4, 8])
                .width(Length::Fill)
                .style(|_| container::Style {
                    background: Some(Background::Color(Color::from_rgb(0.14, 0.18, 0.26))),
                    border: Border {
                        radius: 4.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            );
        }

        if self.evidence_open {
            col = col.push(view_evidence_panel(
                &self.hosts,
                self.evidence_host_id.as_deref(),
                self.evidence_overview.as_ref(),
                self.evidence_change.as_ref(),
                self.evidence_detail.as_ref(),
                self.evidence_loading,
                self.evidence_error.as_deref(),
            ));
            return col.width(Length::Fill).height(Length::Fill).into();
        }

        let Some(thread) = &self.thread else {
            col = col.push(
                container(
                    text("Select a thread from the sidebar or start a new one.")
                        .size(14)
                        .color(Color::from_rgb(0.65, 0.68, 0.74)),
                )
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill),
            );
            return col.width(Length::Fill).height(Length::Fill).into();
        };

        // Header bar
        let mut header = row![
            text_input("Thread title", &self.rename_draft)
                .on_input(Message::RenameDraftChanged)
                .on_submit(Message::CommitRename)
                .size(14)
                .width(Length::FillPortion(2)),
            text(format!(
                "{} · {} · {}",
                thread.info.host_name, thread.info.account_name, thread.info.model_name
            ))
            .size(11)
            .color(Color::from_rgb(0.68, 0.72, 0.80)),
        ]
        .spacing(8)
        .align_y(iced::Alignment::Center);

        for (mode, label) in [
            ("plan", "plan"),
            ("default", "default"),
            ("acceptEdits", "acceptEdits"),
            ("auto", "auto"),
            ("bypassPermissions", "full access"),
        ] {
            let active = thread.info.permission_mode == mode;
            let style = if active {
                if mode == "bypassPermissions" {
                    button::danger
                } else {
                    button::primary
                }
            } else {
                button::secondary
            };
            header = header.push(
                button(text(label).size(10))
                    .on_press(Message::SetPermissionMode(mode.into()))
                    .padding([3, 7])
                    .style(style),
            );
        }

        header = header
            .push(
                button(text(if thread.pinned { "Unpin" } else { "Pin" }).size(11))
                    .on_press(Message::TogglePinThread(thread.id.clone(), !thread.pinned))
                    .padding([3, 7]),
            )
            .push(
                button(text("Terminal").size(11))
                    .on_press(Message::ToggleTerminalDrawer)
                    .padding([3, 7]),
            );

        if thread.state == ThreadState::Running {
            header = header.push(
                button(text("Stop").size(11))
                    .on_press(Message::InterruptTurn)
                    .padding([3, 8])
                    .style(button::danger),
            );
        }
        col = col.push(header);

        // Selection / scroll-status toolbar
        if !self.selection.is_empty() || !self.timeline.at_bottom {
            let mut bar = Row::new().spacing(8).align_y(iced::Alignment::Center);
            if !self.selection.is_empty() {
                bar = bar
                    .push(
                        text(format!("{} selected", self.selection.selected_item_count()))
                            .size(11)
                            .color(Color::from_rgb(0.55, 0.78, 0.98)),
                    )
                    .push(
                        button(text("Copy Selected").size(11))
                            .on_press(Message::CopySelection)
                            .padding([3, 8]),
                    )
                    .push(
                        button(text("Clear").size(11))
                            .on_press(Message::ClearSelection)
                            .padding([3, 8]),
                    );
            }
            if !self.timeline.at_bottom {
                bar = bar.push(
                    button(text("Jump to bottom").size(11))
                        .on_press(Message::JumpToBottom)
                        .padding([3, 8]),
                );
            }
            col = col.push(bar);
        }

        // Virtualized timeline
        let (start, end, top_spacer, bottom_spacer) = self.timeline.visible_window();
        let mut list = Column::new().spacing(ITEM_GAP);
        if top_spacer > 0.0 {
            list = list.push(Space::new().height(Length::Fixed(top_spacer)));
        }
        for (offset, item) in thread.items[start..end].iter().enumerate() {
            let idx = start + offset;
            let card = view_item_card(
                idx,
                item,
                self.expanded_items.contains(&item.id),
                &self.selection,
            );
            list = list.push(MeasureHeight::new(idx, card, Message::ItemMeasured));
        }
        if bottom_spacer > 0.0 {
            list = list.push(Space::new().height(Length::Fixed(bottom_spacer)));
        }
        // Append turn checkpoint/error footers for the latest turn when at bottom.
        if self.timeline.at_bottom
            && let Some(last_turn) = thread.turns.last()
            && let Some(footer) = view_turn_footer(
                last_turn,
                self.turn_diffs.get(&last_turn.id).map(Vec::as_slice),
            )
        {
            list = list.push(footer);
        }

        let timeline_scroll = scrollable(container(list).width(Length::Fill).padding([0, 6]))
            .id(self.scroll_id.clone())
            .height(Length::Fill)
            .on_scroll(Message::TimelineScrolled);
        col = col.push(timeline_scroll);

        // Pending approvals / questions / secrets
        if let Some(req_el) = view_pending_requests(
            &thread.requests,
            &self.secret_drafts,
            &self.question_answers,
        ) {
            col = col.push(req_el);
        }

        for task in &thread.admissions {
            col = col.push(text(format!("Provable · {task}")).size(13));
        }

        // Queued messages
        if let Some(q_el) = view_queued_strip(&thread.queued) {
            col = col.push(q_el);
        }

        // Terminal drawer
        if self.terminal_drawer_open {
            col = col.push(view_terminal_drawer(
                &self.terminals,
                self.active_terminal.as_ref(),
                &self.terminal_input,
                self.hub.is_some(),
            ));
        }

        // Slash command palette or @-mention suggestions
        let draft = self.composer.text();
        let trimmed = draft.trim_start();
        if trimmed.starts_with('/') && !trimmed.contains('\n') {
            let mut palette = Row::new().spacing(6);
            for cmd in slash_commands(trimmed).into_iter().take(6) {
                let insert = if cmd.usage.contains('<') {
                    format!("{} ", cmd.name)
                } else {
                    cmd.name.clone()
                };
                palette = palette.push(
                    button(text(format!("{} — {}", cmd.usage, cmd.description)).size(11))
                        .on_press(Message::ApplySlashCommand(insert))
                        .padding([3, 7]),
                );
            }
            col = col.push(palette);
        } else if !self.mention_suggestions.is_empty() {
            let mut mrow = Row::new().spacing(6);
            for path in self.mention_suggestions.iter().take(6) {
                mrow = mrow.push(
                    button(text(format!("@{path}")).size(11).font(Font::MONOSPACE))
                        .on_press(Message::InsertFileMention(path.clone()))
                        .padding([3, 7]),
                );
            }
            col = col.push(mrow);
        }

        // Composer attachments bar (chips + local path attach)
        if !self.pending_attachments.is_empty() {
            let mut chips = Row::new().spacing(6).align_y(iced::Alignment::Center);
            for (idx, att) in self.pending_attachments.iter().enumerate() {
                chips = chips.push(
                    button(text(format!("📎 {} ×", att.name)).size(11))
                        .on_press(Message::RemoveAttachment(idx))
                        .padding([2, 7]),
                );
            }
            col = col.push(chips);
        }
        let attach_row = row![
            text_input("Attach file/image path…", &self.attachment_path_draft)
                .on_input(Message::AttachmentPathChanged)
                .on_submit(Message::AddAttachment)
                .size(11)
                .width(Length::Fill),
            button(text("Attach").size(11))
                .on_press(Message::AddAttachment)
                .padding([3, 8]),
        ]
        .spacing(6)
        .align_y(iced::Alignment::Center);
        col = col.push(attach_row);

        // Multiline composer (Enter submits, Shift+Enter inserts newline)
        let editor = text_editor(&self.composer)
            .id("composer")
            .placeholder("Send a message… (Enter to send, Shift+Enter for newline, / for commands)")
            .on_action(Message::ComposerAction)
            .key_binding(|kp| {
                if matches!(
                    kp.key.as_ref(),
                    keyboard::Key::Named(keyboard::key::Named::Enter)
                ) && !kp.modifiers.shift()
                {
                    Some(text_editor::Binding::Custom(Message::SubmitComposer))
                } else {
                    text_editor::Binding::from_key_press(kp)
                }
            })
            .height(Length::Fixed(72.0));

        let send_label = if thread.state == ThreadState::Running {
            "Queue"
        } else {
            "Send"
        };
        let composer_row = row![
            editor,
            button(text(send_label).size(13))
                .on_press(Message::SubmitComposer)
                .padding([10, 16]),
        ]
        .spacing(8)
        .align_y(iced::Alignment::End);
        col = col.push(composer_row);

        col.width(Length::Fill).height(Length::Fill).into()
    }

    fn view_modal(&self) -> Option<Element<'_, Message>> {
        match &self.modal {
            Modal::None => None,
            Modal::EnrollHost {
                address,
                label,
                code,
                status,
            } => {
                let mut col = column![
                    text("Enroll Host").size(15),
                    text_input("host:port", address)
                        .on_input(Message::EnrollAddressChanged)
                        .size(13),
                    text_input("Device label", label)
                        .on_input(Message::EnrollLabelChanged)
                        .size(13),
                ]
                .spacing(8);
                if let Some(c) = code {
                    col = col.push(
                        text(format!("Approval code: {c}"))
                            .size(16)
                            .font(Font::MONOSPACE)
                            .color(Color::from_rgb(0.45, 0.88, 0.55)),
                    );
                }
                if let Some(st) = status {
                    col = col.push(text(st).size(12));
                }
                col = col.push(
                    row![
                        button(text("Start Enrollment").size(12))
                            .on_press(Message::SubmitEnroll)
                            .padding([5, 12]),
                        button(text("Close").size(12))
                            .on_press(Message::CloseModal)
                            .padding([5, 10]),
                    ]
                    .spacing(8),
                );
                Some(modal_box(col))
            }
            Modal::NewThread {
                host_id,
                path,
                account_id,
                model,
                permission_mode,
                worktree,
                prompt,
            } => {
                let choices = self
                    .shell
                    .as_ref()
                    .map(|s| s.eligible_accounts(host_id, path, &[]))
                    .unwrap_or_default();
                let ready = choices.iter().any(|a| a.id == *account_id && a.signed_in);
                let mut subscriptions = Column::new().spacing(4);
                if choices.is_empty() {
                    subscriptions = subscriptions
                        .push(text("No subscription for this folder on this host").size(12));
                }
                for a in choices {
                    let state = if a.signed_in {
                        ""
                    } else if a.requires_import {
                        " (import on host)"
                    } else {
                        " (signed out)"
                    };
                    let label = format!(
                        "{}{}{}",
                        if a.id == *account_id { "✓ " } else { "" },
                        a.name,
                        state
                    );
                    subscriptions = subscriptions.push(
                        button(text(label).size(12)).on_press_maybe(
                            a.signed_in
                                .then(|| Message::NewThreadAccountChanged(a.id.clone())),
                        ),
                    );
                }
                let hosts = self.hosts.iter().fold(Row::new().spacing(5), |row, h| {
                    row.push(
                        button(
                            text(format!(
                                "{}{}",
                                if h.id == *host_id { "✓ " } else { "" },
                                h.name
                            ))
                            .size(12),
                        )
                        .on_press(Message::NewThreadHostChanged(h.id.clone())),
                    )
                });
                let col = column![
                    text("New Thread").size(15),
                    hosts,
                    text_input("Project path on host", path)
                        .on_input(Message::NewThreadPathChanged)
                        .size(12),
                    text("Subscription").size(12),
                    scrollable(subscriptions).height(100),
                    text_input("Model", model)
                        .on_input(Message::NewThreadModelChanged)
                        .size(12),
                    row![
                        text_input(
                            "Permission mode (plan/default/acceptEdits/auto/bypassPermissions)",
                            permission_mode
                        )
                        .on_input(Message::NewThreadModeChanged)
                        .size(12)
                        .width(Length::Fill),
                        button(
                            text(if *worktree {
                                "Worktree: ON"
                            } else {
                                "Worktree: OFF"
                            })
                            .size(11)
                        )
                        .on_press(Message::NewThreadWorktreeToggled(!*worktree))
                        .padding([4, 8]),
                    ]
                    .spacing(6),
                    text_input("First message…", prompt)
                        .on_input(Message::NewThreadPromptChanged)
                        .on_submit(Message::SubmitNewThread)
                        .size(13),
                    row![
                        button(text("Start Thread").size(12))
                            .on_press_maybe(ready.then_some(Message::SubmitNewThread))
                            .padding([5, 12]),
                        button(text("Cancel").size(12))
                            .on_press(Message::CloseModal)
                            .padding([5, 10]),
                    ]
                    .spacing(8),
                ]
                .spacing(6);
                Some(modal_box(col))
            }
            Modal::Accounts {
                host_id,
                provider,
                label,
                signing_in_account_id: _,
                challenge,
                code_draft,
                status,
                busy,
            } => {
                let mut col = Column::new().spacing(8).push(
                    text("Provider Logins (fresh isolated accounts)")
                        .size(15)
                        .color(Color::from_rgb(0.94, 0.96, 1.0)),
                );

                // Host selector
                if !self.hosts.is_empty() {
                    let mut host_row = Row::new().spacing(6);
                    for h in &self.hosts {
                        let active = h.id == *host_id;
                        host_row = host_row.push(
                            button(text(&h.name).size(11))
                                .on_press(Message::AccountsHostChanged(h.id.clone()))
                                .padding([3, 8])
                                .style(if active {
                                    button::primary
                                } else {
                                    button::secondary
                                }),
                        );
                    }
                    col = col.push(host_row);
                }

                // Existing logins on the selected host
                if let Some(shell) = &self.shell {
                    for acct in shell.accounts.iter().filter(|a| a.host_id == *host_id) {
                        let mut r = row![
                            text(&acct.name)
                                .size(12)
                                .color(Color::from_rgb(0.92, 0.95, 1.0)),
                            text(if acct.signed_in {
                                acct.email.as_deref().unwrap_or("signed in")
                            } else {
                                "signed out"
                            })
                            .size(11)
                            .color(if acct.signed_in {
                                Color::from_rgb(0.36, 0.84, 0.50)
                            } else {
                                Color::from_rgb(0.95, 0.76, 0.32)
                            })
                            .width(Length::Fill),
                        ]
                        .spacing(8)
                        .align_y(iced::Alignment::Center);
                        if acct.requires_import {
                            r = r.push(text("Host import").size(11));
                        } else if !acct.signed_in {
                            r = r.push(
                                button(text("Sign in").size(11))
                                    .on_press(Message::StartAccountSignIn {
                                        host_id: acct.host_id.clone(),
                                        account_id: acct.id.clone(),
                                    })
                                    .padding([3, 8]),
                            );
                        }
                        col = col.push(r);
                    }
                }

                let managed = self
                    .hosts
                    .iter()
                    .find(|h| h.id == *host_id)
                    .and_then(|h| h.catalog.as_ref())
                    .is_some_and(|c| c.managed);
                if managed {
                    col = col.push(
                        text("Managed declaratively by Nix (read-only)")
                            .size(11)
                            .color(Color::from_rgb(0.62, 0.68, 0.78)),
                    );
                } else {
                    // Add fresh isolated login form (only shown on unmanaged hosts)
                    let providers: Vec<(String, String)> = self
                        .hosts
                        .iter()
                        .find(|h| h.id == *host_id)
                        .and_then(|h| h.catalog.as_ref())
                        .map(|c| {
                            c.providers
                                .iter()
                                .map(|p| (p.kind.clone(), p.name.clone()))
                                .collect()
                        })
                        .filter(|v: &Vec<_>| !v.is_empty())
                        .unwrap_or_else(|| {
                            vec![
                                ("claude".into(), "Claude".into()),
                                ("antigravity".into(), "Antigravity".into()),
                                ("codex".into(), "Codex".into()),
                            ]
                        });
                    let mut prov_row = Row::new().spacing(6);
                    for (kind, name) in providers {
                        let active = kind == *provider;
                        prov_row = prov_row.push(
                            button(text(name).size(11))
                                .on_press(Message::AccountsProviderChanged(kind))
                                .padding([3, 8])
                                .style(if active {
                                    button::primary
                                } else {
                                    button::secondary
                                }),
                        );
                    }
                    col = col.push(prov_row).push(
                        row![
                            text_input("Login name (e.g. personal, work)", label)
                                .on_input(Message::AccountsLabelChanged)
                                .on_submit(Message::SubmitAddAccount)
                                .size(12)
                                .width(Length::Fill),
                            button(text("Add Login").size(12))
                                .on_press(Message::SubmitAddAccount)
                                .padding([4, 10]),
                        ]
                        .spacing(6),
                    );
                }

                // Interactive sign-in step (supports both paste-code and Codex device-code flows)
                if let Some(ch) = challenge {
                    col = col.push(
                        row![
                            text(format!("Sign-in URL: {}", ch.url))
                                .size(11)
                                .color(Color::from_rgb(0.45, 0.74, 0.96))
                                .width(Length::Fill),
                            button(text("Copy URL").size(10))
                                .on_press(Message::CopyText(ch.url.clone()))
                                .padding([3, 7]),
                        ]
                        .spacing(6)
                        .align_y(iced::Alignment::Center),
                    );
                    if let Some(uc) = &ch.user_code {
                        col = col
                            .push(
                                row![
                                    text(format!("One-time code: {uc}"))
                                        .size(14)
                                        .font(Font::MONOSPACE)
                                        .color(Color::from_rgb(0.45, 0.88, 0.55))
                                        .width(Length::Fill),
                                    button(text("Copy Code").size(10))
                                        .on_press(Message::CopyText(uc.clone()))
                                        .padding([3, 7]),
                                ]
                                .spacing(6)
                                .align_y(iced::Alignment::Center),
                            )
                            .push(
                                button(text("I've signed in").size(12))
                                    .on_press(Message::FinishAccountSignIn)
                                    .padding([5, 12]),
                            );
                    } else {
                        col = col.push(
                            row![
                                text_input("Paste code from browser…", code_draft)
                                    .on_input(Message::AccountSignInCodeChanged)
                                    .on_submit(Message::FinishAccountSignIn)
                                    .size(12)
                                    .width(Length::Fill),
                                button(text("Finish Sign-In").size(12))
                                    .on_press(Message::FinishAccountSignIn)
                                    .padding([4, 10]),
                            ]
                            .spacing(6),
                        );
                    }
                }

                if let Some(st) = status {
                    col = col.push(text(st).size(11).color(Color::from_rgb(0.86, 0.90, 0.98)));
                }
                let mut close_btn = button(text("Close").size(12)).padding([5, 10]);
                if !*busy {
                    close_btn = close_btn.on_press(Message::CloseModal);
                }
                col = col.push(close_btn);
                Some(modal_box(col))
            }
        }
    }

    fn handle_hub_change(&mut self, change: HubChange) -> Task<Message> {
        let Some(hub) = self.hub.clone() else {
            return Task::none();
        };
        match change {
            HubChange::Hosts => {
                self.hosts = hub.hosts();
            }
            HubChange::Shell => {
                self.shell = hub.shell();
            }
            HubChange::Thread { id } => {
                if self.selected_thread_id.as_deref() == Some(id.as_str())
                    && let Some(view) = hub.thread_shared(&id)
                {
                    let was_bottom = self.timeline.at_bottom;
                    self.set_thread_view(view);
                    if was_bottom {
                        return self.sync_scroll_widget();
                    }
                }
            }
            HubChange::Terminal { id } => {
                if self.active_terminal_id.as_deref() == Some(id.as_str()) {
                    self.active_terminal = hub.terminal(&id);
                }
            }
        }
        Task::none()
    }

    fn dispatch_slash_action(&mut self, action: SlashAction) -> Task<Message> {
        match action {
            SlashAction::SetMode { mode } => self.update(Message::SetPermissionMode(mode)),
            SlashAction::Rename { title } => {
                self.rename_draft = title;
                self.update(Message::CommitRename)
            }
            SlashAction::Pin { pinned } => {
                let Some(id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.update(Message::TogglePinThread(id, pinned))
            }
            SlashAction::Archive => {
                let Some(id) = self.selected_thread_id.clone() else {
                    return Task::none();
                };
                self.update(Message::ArchiveThread(id, true))
            }
            SlashAction::OpenTerminal => self.update(Message::OpenTerminal),
            SlashAction::Interrupt => self.update(Message::InterruptTurn),
        }
    }

    fn mark_request_locally(&mut self, request_id: &str, state: nc_client::view::RequestState) {
        if let Some(t) = &mut self.thread
            && let Some(r) = t.requests.iter_mut().find(|r| r.id == request_id)
        {
            r.state = state;
        }
    }

    fn sync_scroll_widget(&self) -> Task<Message> {
        iced::widget::operation::scroll_to(
            self.scroll_id.clone(),
            scrollable::AbsoluteOffset {
                x: 0.0,
                y: self.timeline.scroll_y,
            },
        )
    }

    fn hub_task<F, Fut>(&self, f: F) -> Task<Message>
    where
        F: FnOnce(Arc<Hub>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = nc_client::Result<String>> + Send + 'static,
    {
        let Some(hub) = self.hub.clone() else {
            return Task::none();
        };
        Task::perform(
            async move { f(hub).await.map_err(|e| e.to_string()) },
            Message::CommandDone,
        )
    }
}

fn modal_box<'a>(content: Column<'a, Message>) -> Element<'a, Message> {
    container(content)
        .padding(14)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.12, 0.14, 0.18))),
            border: Border {
                color: Color::from_rgb(0.32, 0.56, 0.90),
                width: 1.5,
                radius: 6.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn extract_at_query(text: &str) -> Option<&str> {
    let token = text.split_whitespace().last()?;
    let rest = token.strip_prefix('@')?;
    (!rest.is_empty()).then_some(rest)
}

fn replace_at_query(text: &str, path: &str) -> String {
    if let Some(idx) = text.rfind('@') {
        format!("{}@{path} ", &text[..idx])
    } else {
        format!("{text}@{path} ")
    }
}

fn guess_mime(name: &str) -> &'static str {
    let ext = std::path::Path::new(name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "md" => "text/markdown",
        "txt" | "log" | "rs" | "swift" | "nix" | "toml" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn hostname_fallback() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "linux".into())
}

struct HubSubKey(Arc<Hub>);

impl std::hash::Hash for HubSubKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

fn hub_change_stream(key: &HubSubKey) -> iced::futures::stream::BoxStream<'static, Message> {
    let rx = key.0.changes();
    Box::pin(iced::futures::stream::unfold(rx, |maybe_rx| async move {
        let mut rx = maybe_rx?;
        let change = rx.recv().await?;
        Some((Message::HubChanged(change), Some(rx)))
    }))
}
