//! Single-host Provable Evidence panel for the Iced Linux client.
//!
//! Thin native renderer of `EvidenceOverviewPanel` (`provable.status.v4`, zero network) and
//! `EvidenceSectionPanel` (`provable.change.v2` and `provable.evidence.v1`). Keeps all five
//! states (`done`, `waiting`, `held`, `not_seen`, `unread`) visually distinct, displays `said`
//! verbatim without parsing, respects machine holds, and uses the term "judgement".

use iced::widget::{Column, Row, button, column, container, row, scrollable, text};
use iced::{Alignment, Background, Border, Color, Element, Length};
use nc_client::view::{
    EvidenceEntry, EvidenceLevel, EvidenceOverviewPanel, EvidenceSectionPanel, EvidenceState,
    EvidenceTone, HostView,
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

fn tone_color(tone: EvidenceTone) -> Color {
    match tone {
        EvidenceTone::Good => Color::from_rgb(0.36, 0.84, 0.50),
        EvidenceTone::Info => Color::from_rgb(0.45, 0.74, 0.96),
        EvidenceTone::Warning => Color::from_rgb(0.95, 0.76, 0.32),
        EvidenceTone::Danger => Color::from_rgb(0.94, 0.38, 0.38),
        EvidenceTone::Held => Color::from_rgb(0.76, 0.56, 0.98),
        EvidenceTone::Neutral => Color::from_rgb(0.62, 0.66, 0.74),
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

fn view_entry<'a>(entry: &'a EvidenceEntry, indent: bool) -> Element<'a, Message> {
    let mut line = Row::new().spacing(6).align_y(Alignment::Center);
    if indent {
        line = line.push(text("  ").size(10));
    }
    if let (Some(st), Some(label)) = (entry.state, &entry.state_label) {
        line = line.push(badge(label.clone(), state_color(st)));
    }
    for b in &entry.badges {
        line = line.push(badge(b.label.clone(), tone_color(b.tone)));
    }
    line = line.push(
        text(&entry.title)
            .size(11)
            .color(Color::from_rgb(0.92, 0.95, 1.0)),
    );
    if let Some(sub) = &entry.subtitle {
        line = line.push(text(sub).size(11).color(Color::from_rgb(0.68, 0.72, 0.80)));
    }
    if let Some(said) = &entry.said {
        line = line.push(text(said).size(11).color(Color::from_rgb(0.78, 0.82, 0.88)));
    }
    if let Some(at) = &entry.at {
        line = line.push(
            text(format!("({at})"))
                .size(10)
                .color(Color::from_rgb(0.55, 0.60, 0.68)),
        );
    }
    for fact in &entry.facts {
        line = line.push(
            text(format!("{} {}", fact.label, fact.value))
                .size(10)
                .color(Color::from_rgb(0.56, 0.62, 0.72)),
        );
    }

    if entry.children.is_empty() {
        return line.into();
    }
    let mut col = Column::new().spacing(4).push(line);
    for child in &entry.children {
        col = col.push(view_entry(child, true));
    }
    col.into()
}

fn view_section_panel<'a>(panel: &'a EvidenceSectionPanel) -> Element<'a, Message> {
    let mut top = Row::new().spacing(8).align_y(Alignment::Center).push(
        text(&panel.title)
            .size(14)
            .color(Color::from_rgb(0.94, 0.96, 1.0)),
    );
    if let (Some(st), Some(label)) = (panel.state, &panel.state_label) {
        top = top.push(badge(label.clone(), state_color(st)));
    }
    for b in &panel.badges {
        top = top.push(badge(b.label.clone(), tone_color(b.tone)));
    }
    top = top
        .push(
            text(&panel.subtitle)
                .size(11)
                .color(Color::from_rgb(0.72, 0.78, 0.86)),
        )
        .push(
            text(format!("({})", panel.schema))
                .size(10)
                .color(Color::from_rgb(0.55, 0.60, 0.70)),
        );

    let mut col = Column::new().spacing(6).push(top);
    if let Some(summary) = &panel.summary {
        col = col.push(
            text(summary)
                .size(12)
                .color(Color::from_rgb(0.86, 0.90, 0.96)),
        );
    }
    for fact in &panel.facts {
        col = col.push(
            text(format!("{}: {}", fact.label, fact.value))
                .size(11)
                .color(Color::from_rgb(0.80, 0.86, 0.94)),
        );
    }
    if !panel.alerts.is_empty() {
        col = col.push(
            text(format!("Gaps: {}", panel.alerts.join("; ")))
                .size(11)
                .color(Color::from_rgb(0.96, 0.50, 0.50)),
        );
    }
    for entry in &panel.entries {
        col = col.push(view_entry(entry, false));
    }
    card(col.into())
}

pub fn view_evidence_panel<'a>(
    hosts: &'a [HostView],
    active_host_id: Option<&'a str>,
    overview: Option<&'a EvidenceOverviewPanel>,
    change: Option<&'a EvidenceSectionPanel>,
    detail: Option<&'a EvidenceSectionPanel>,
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
            summary_col =
                summary_col.push(text(r).size(11).color(Color::from_rgb(0.84, 0.86, 0.92)));
        }
        body = body.push(card(summary_col.into()));

        if !ov.deployments.is_empty() {
            let mut dep_col = Column::new().spacing(4).push(
                text("Deployments")
                    .size(13)
                    .color(Color::from_rgb(0.86, 0.90, 0.98)),
            );
            for d in &ov.deployments {
                dep_col = dep_col.push(view_entry(d, false));
            }
            body = body.push(card(dep_col.into()));
        }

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
                text(&repo.summary)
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
            for detail in &repo.details {
                repo_col = repo_col.push(view_entry(detail, false));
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

    if let Some(ch) = change {
        body = body.push(view_section_panel(ch));
    }
    if let Some(ev) = detail {
        body = body.push(view_section_panel(ev));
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
