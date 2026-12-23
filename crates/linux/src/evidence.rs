//! Single-host Provable Evidence panel for the Iced Linux client.
//!
//! Renders cached `provable.status.v4` host overview (zero network) and on-demand
//! `provable.change.v2` / `provable.evidence.v1` detail panels. Keeps all five states
//! (`done`, `waiting`, `held`, `not_seen`, `unread`) visually distinct, displays `said`
//! verbatim without parsing, respects machine holds, and uses the term "judgement".

use iced::widget::{Column, Row, button, column, container, row, scrollable, text};
use iced::{Alignment, Background, Border, Color, Element, Length};
use nc_client::view::{
    ChangeDetailView, EvidenceDetailView, EvidenceLevel, EvidenceOverviewView, EvidenceState,
    HostView,
};

use crate::app::Message;

fn level_color(level: EvidenceLevel) -> Color {
    match level {
        EvidenceLevel::Ok => Color::from_rgb(0.36, 0.84, 0.50),
        EvidenceLevel::Attention => Color::from_rgb(0.95, 0.76, 0.32),
        EvidenceLevel::Failing => Color::from_rgb(0.94, 0.38, 0.38),
        EvidenceLevel::Unknown => Color::from_rgb(0.62, 0.66, 0.74),
    }
}

/// Distinct colors for all five states (`done`, `waiting`, `held`, `not_seen`, `unread`).
/// Never collapses `not_seen` ("asked and has no record") and `unread` ("could not ask").
pub fn state_color(state: EvidenceState) -> Color {
    match state {
        EvidenceState::Done => Color::from_rgb(0.36, 0.84, 0.50),
        EvidenceState::Waiting => Color::from_rgb(0.95, 0.76, 0.32),
        EvidenceState::Held => Color::from_rgb(0.76, 0.56, 0.98),
        EvidenceState::NotSeen => Color::from_rgb(0.45, 0.74, 0.96),
        EvidenceState::Unread => Color::from_rgb(0.94, 0.44, 0.44),
        EvidenceState::Unknown => Color::from_rgb(0.62, 0.66, 0.74),
    }
}

fn badge<'a>(label: String, color: Color) -> Element<'a, Message> {
    container(text(label).size(10).color(color))
        .padding([2, 6])
        .style(move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.16, ..color })),
            border: Border {
                color: Color { a: 0.55, ..color },
                width: 1.0,
                radius: 4.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn card<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    container(content)
        .padding(10)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.11, 0.12, 0.15))),
            border: Border {
                color: Color::from_rgb(0.22, 0.24, 0.30),
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        })
        .into()
}

pub fn view_evidence_panel<'a>(
    hosts: &'a [HostView],
    active_host_id: Option<&'a str>,
    overview: Option<&'a EvidenceOverviewView>,
    change: Option<&'a ChangeDetailView>,
    detail: Option<&'a EvidenceDetailView>,
    loading: bool,
    error: Option<&'a str>,
) -> Element<'a, Message> {
    let mut header = Row::new().spacing(8).align_y(Alignment::Center).push(
        text("Provable Evidence")
            .size(16)
            .color(Color::from_rgb(0.94, 0.96, 1.0)),
    );

    for h in hosts {
        let selected = active_host_id == Some(h.id.as_str());
        header = header.push(
            button(text(&h.name).size(11))
                .on_press(Message::SelectEvidenceHost(h.id.clone()))
                .padding([3, 8])
                .style(if selected {
                    button::primary
                } else {
                    button::secondary
                }),
        );
    }

    header = header
        .push(
            button(text(if loading { "Loading…" } else { "Refresh" }).size(11))
                .on_press(Message::RefreshEvidenceOverview)
                .padding([3, 8]),
        )
        .push(
            button(text("Close").size(11))
                .on_press(Message::ToggleEvidencePanel)
                .padding([3, 8])
                .style(button::secondary),
        );

    let mut body = Column::new().spacing(10).width(Length::Fill);

    if let Some(err) = error {
        body = body.push(
            container(
                text(format!("Evidence error: {err}"))
                    .size(12)
                    .color(Color::from_rgb(0.98, 0.62, 0.62)),
            )
            .padding(8)
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgb(0.24, 0.11, 0.12))),
                border: Border {
                    color: Color::from_rgb(0.70, 0.25, 0.28),
                    width: 1.0,
                    radius: 5.0.into(),
                },
                ..Default::default()
            }),
        );
    }

    if let Some(ov) = overview {
        let held = !ov.held.is_empty();
        let meta_row = row![
            badge(ov.level.label().to_owned(), level_color(ov.level)),
            text(format!("host: {}", ov.host_name))
                .size(12)
                .color(Color::from_rgb(0.86, 0.90, 0.96)),
            text(format!("schema: {}", ov.schema))
                .size(11)
                .color(Color::from_rgb(0.58, 0.64, 0.74)),
            text(format!("updated: {}", ov.at))
                .size(11)
                .color(Color::from_rgb(0.58, 0.64, 0.74)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut summary_col = Column::new().spacing(6).push(meta_row);

        if held {
            let hold_color = state_color(EvidenceState::Held);
            summary_col = summary_col.push(
                container(
                    text(format!(
                        "Machine held ({}) — on-demand Change & Judgement queries paused.",
                        ov.held.join(", ")
                    ))
                    .size(12)
                    .color(hold_color),
                )
                .padding(8)
                .width(Length::Fill)
                .style(move |_| container::Style {
                    background: Some(Background::Color(Color {
                        a: 0.15,
                        ..hold_color
                    })),
                    border: Border {
                        color: hold_color,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }),
            );
        }

        if !ov.waiting.is_empty() {
            summary_col = summary_col.push(
                text(format!("Machine waiting: {}", ov.waiting.join(", ")))
                    .size(11)
                    .color(Color::from_rgb(0.95, 0.78, 0.36)),
            );
        }

        for r in &ov.reasons {
            summary_col = summary_col.push(
                text(format!("[{}] {}", r.kind, r.text))
                    .size(11)
                    .color(Color::from_rgb(0.84, 0.86, 0.92)),
            );
        }

        body = body.push(card(summary_col.into()));

        if !ov.deploying.is_empty() {
            let mut dep_col = Column::new().spacing(4).push(
                text("Deployments")
                    .size(13)
                    .color(Color::from_rgb(0.86, 0.90, 0.98)),
            );
            for d in &ov.deploying {
                let mut line = row![
                    badge(
                        if d.in_place {
                            "in place".into()
                        } else {
                            "pending".into()
                        },
                        if d.in_place {
                            level_color(EvidenceLevel::Ok)
                        } else {
                            level_color(EvidenceLevel::Attention)
                        },
                    ),
                    text(&d.name)
                        .size(12)
                        .color(Color::from_rgb(0.92, 0.95, 1.0)),
                    text(format!("{} @ {}", d.target, d.short_commit))
                        .size(11)
                        .color(Color::from_rgb(0.68, 0.72, 0.80)),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if let Some(why) = &d.waiting_why {
                    let since = d
                        .waiting_since
                        .as_deref()
                        .map(|s| format!(" (since {s})"))
                        .unwrap_or_default();
                    line = line.push(
                        text(format!("waiting: {why}{since}"))
                            .size(11)
                            .color(Color::from_rgb(0.95, 0.76, 0.34)),
                    );
                }
                dep_col = dep_col.push(line);
            }
            body = body.push(card(dep_col.into()));
        }

        // Repositories table
        let mut repos_col = Column::new().spacing(8).push(
            text(format!("Repositories ({})", ov.repositories.len()))
                .size(13)
                .color(Color::from_rgb(0.86, 0.90, 0.98)),
        );
        for repo in &ov.repositories {
            let mut change_btn = button(text("Change").size(11)).padding([3, 8]);
            let mut judgement_btn = button(text("Judgement").size(11)).padding([3, 8]);
            if !held {
                change_btn = change_btn.on_press(Message::LoadEvidenceChange {
                    host_id: ov.host_id.clone(),
                    folder: repo.folder.clone(),
                    target: Some(repo.default_target.clone()),
                });
                judgement_btn = judgement_btn.on_press(Message::LoadEvidenceDetail {
                    host_id: ov.host_id.clone(),
                    folder: repo.folder.clone(),
                    target: repo.default_target.clone(),
                });
            }

            let top = row![
                badge(repo.level.label().to_owned(), level_color(repo.level)),
                text(&repo.name)
                    .size(13)
                    .color(Color::from_rgb(0.94, 0.96, 1.0)),
                text(format!(
                    "checks: {} ok / {} attn / {} fail{}",
                    repo.checks_ok,
                    repo.checks_attention,
                    repo.checks_failing,
                    if repo.running_count > 0 {
                        format!(" · {} running", repo.running_count)
                    } else {
                        String::new()
                    }
                ))
                .size(11)
                .color(Color::from_rgb(0.72, 0.76, 0.84))
                .width(Length::Fill),
                change_btn,
                judgement_btn,
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            let mut repo_col = Column::new().spacing(4).push(top).push(
                text(format!("{} · updated {}", repo.folder, repo.updated_at))
                    .size(10)
                    .color(Color::from_rgb(0.55, 0.60, 0.70)),
            );

            for t in &repo.targets {
                let behind_txt = if t.behind.is_empty() {
                    String::new()
                } else {
                    format!(" · behind: {}", t.behind.join(", "))
                };
                repo_col = repo_col.push(
                    text(format!(
                        "target {}: {} @ {} ({}){}",
                        t.target,
                        t.level.label(),
                        t.short_commit,
                        t.at,
                        behind_txt
                    ))
                    .size(11)
                    .color(Color::from_rgb(0.78, 0.82, 0.90)),
                );
            }
            for take in &repo.takes {
                repo_col = repo_col.push(
                    text(format!(
                        "take {} ({}) @ {} — {}",
                        take.input,
                        take.level.label(),
                        take.short_commit,
                        take.said
                    ))
                    .size(11)
                    .color(Color::from_rgb(0.70, 0.76, 0.84)),
                );
            }
            repos_col = repos_col.push(card(repo_col.into()));
        }
        body = body.push(repos_col);
    } else if !loading && error.is_none() {
        body = body.push(card(
            text("Click Refresh to read this host's cached Provable status.json.")
                .size(12)
                .color(Color::from_rgb(0.68, 0.72, 0.80))
                .into(),
        ));
    }

    // On-demand Change panel (provable.change.v2)
    if let Some(ch) = change {
        let mut ch_col = Column::new().spacing(6).push(
            row![
                text("Change Progress")
                    .size(14)
                    .color(Color::from_rgb(0.94, 0.96, 1.0)),
                badge(ch.stands_label.clone(), state_color(ch.stands)),
                text(format!("{} @ {}", ch.target, ch.short_commit))
                    .size(11)
                    .color(Color::from_rgb(0.72, 0.78, 0.86)),
                text(format!("({})", ch.schema))
                    .size(10)
                    .color(Color::from_rgb(0.55, 0.60, 0.70)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
        if !ch.subject.is_empty() {
            ch_col = ch_col.push(
                text(&ch.subject)
                    .size(12)
                    .color(Color::from_rgb(0.86, 0.90, 0.96)),
            );
        }
        for stage in &ch.stages {
            let mut st_col = Column::new().spacing(4).push(
                row![
                    badge(stage.state_label.clone(), state_color(stage.state)),
                    text(&stage.stage)
                        .size(12)
                        .color(Color::from_rgb(0.92, 0.95, 1.0)),
                    text(&stage.said)
                        .size(11)
                        .color(Color::from_rgb(0.78, 0.82, 0.88)),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
            for part in &stage.parts {
                let mut part_row = row![
                    text("  ").size(10),
                    badge(part.state_label.clone(), state_color(part.state)),
                    text(&part.who)
                        .size(11)
                        .color(Color::from_rgb(0.88, 0.92, 0.98)),
                    text(&part.said)
                        .size(11)
                        .color(Color::from_rgb(0.76, 0.80, 0.86)),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if let Some(at) = &part.at {
                    part_row = part_row.push(
                        text(format!("({at})"))
                            .size(10)
                            .color(Color::from_rgb(0.55, 0.60, 0.68)),
                    );
                }
                st_col = st_col.push(part_row);
            }
            ch_col = ch_col.push(st_col);
        }
        body = body.push(card(ch_col.into()));
    }

    // On-demand Judgement & Evidence Chain panel (provable.evidence.v1)
    if let Some(ev) = detail {
        let mut ev_col = Column::new().spacing(6).push(
            row![
                text("Judgement & Evidence Chain")
                    .size(14)
                    .color(Color::from_rgb(0.94, 0.96, 1.0)),
                badge(
                    if ev.complete {
                        "complete".into()
                    } else {
                        "incomplete".into()
                    },
                    if ev.complete {
                        level_color(EvidenceLevel::Ok)
                    } else {
                        level_color(EvidenceLevel::Attention)
                    },
                ),
                badge(
                    if ev.admitted {
                        "admitted".into()
                    } else {
                        "not admitted".into()
                    },
                    if ev.admitted {
                        level_color(EvidenceLevel::Ok)
                    } else {
                        level_color(EvidenceLevel::Failing)
                    },
                ),
                text(format!("{} @ {}", ev.target, ev.short_commit))
                    .size(11)
                    .color(Color::from_rgb(0.72, 0.78, 0.86)),
                text(format!("({})", ev.schema))
                    .size(10)
                    .color(Color::from_rgb(0.55, 0.60, 0.70)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        if let Some(ch) = &ev.channel {
            let keys = if ch.signed_by.is_empty() {
                "none".into()
            } else {
                ch.signed_by.join(" · ")
            };
            ev_col = ev_col.push(
                text(format!(
                    "Channel: signed={} · names={} · at={} · signed_by: {}",
                    ch.signed,
                    ch.names.as_deref().unwrap_or("—"),
                    ch.at.as_deref().unwrap_or("—"),
                    keys
                ))
                .size(11)
                .color(Color::from_rgb(0.80, 0.86, 0.94)),
            );
        }

        if !ev.gaps.is_empty() {
            ev_col = ev_col.push(
                text(format!("Gaps: {}", ev.gaps.join("; ")))
                    .size(11)
                    .color(Color::from_rgb(0.96, 0.50, 0.50)),
            );
        }

        for req in &ev.requirements {
            let mut req_row = row![
                badge(
                    if req.met {
                        "met".into()
                    } else {
                        "unmet".into()
                    },
                    if req.met {
                        level_color(EvidenceLevel::Ok)
                    } else {
                        level_color(EvidenceLevel::Failing)
                    },
                ),
                text(&req.name)
                    .size(11)
                    .color(Color::from_rgb(0.92, 0.95, 1.0)),
                text(&req.said)
                    .size(11)
                    .color(Color::from_rgb(0.76, 0.80, 0.86)),
            ]
            .spacing(6)
            .align_y(Alignment::Center);
            if let Some(conf) = &req.confined {
                let conf_color = match conf.as_str() {
                    "provable" => Color::from_rgb(0.36, 0.84, 0.50),
                    "inherited" => Color::from_rgb(0.45, 0.74, 0.96),
                    "none" => Color::from_rgb(0.95, 0.76, 0.32),
                    _ => Color::from_rgb(0.62, 0.68, 0.78),
                };
                req_row = req_row.push(badge(format!("confined: {conf}"), conf_color));
            }
            if let Some(by) = &req.signed_by {
                req_row = req_row.push(
                    text(format!("by {by}"))
                        .size(10)
                        .color(Color::from_rgb(0.56, 0.62, 0.72)),
                );
            }
            ev_col = ev_col.push(req_row);
        }

        body = body.push(card(ev_col.into()));
    }

    column![
        header,
        scrollable(body).height(Length::Fill).width(Length::Fill),
    ]
    .spacing(10)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}
