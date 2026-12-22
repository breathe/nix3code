//! Interactive PTY terminal drawer view driven by [`nc_client::view::TerminalView`].

use iced::widget::{button, column, container, row, scrollable, text, text_input};
use iced::{Background, Border, Color, Element, Font, Length};
use nc_client::view::{TerminalInfoView, TerminalStateView, TerminalView};

use crate::app::Message;

/// Render the bottom terminal drawer showing open terminals, readable scrollback, and input bar.
pub fn view_terminal_drawer<'a>(
    terminals: &'a [TerminalInfoView],
    active: Option<&'a TerminalView>,
    input_value: &'a str,
    can_open: bool,
) -> Element<'a, Message> {
    let mut header = row![
        text("Terminal").size(13).font(Font::MONOSPACE),
        button(text("+ New").size(11))
            .on_press_maybe(can_open.then_some(Message::OpenTerminal))
            .padding([3, 8]),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center);

    for info in terminals {
        let is_selected = active.is_some_and(|a| a.info.id == info.id);
        let label = format!("{} ({})", short_shell(&info.shell), info.status_label);
        let id = info.id.clone();
        header = header.push(
            button(text(label).size(11))
                .on_press(Message::SelectTerminal(id))
                .padding([3, 8])
                .style(if is_selected {
                    button::primary
                } else {
                    button::secondary
                }),
        );
    }

    header = header.push(
        container(
            button(text("Close Drawer").size(11))
                .on_press(Message::ToggleTerminalDrawer)
                .padding([3, 8]),
        )
        .width(Length::Fill)
        .align_x(iced::alignment::Horizontal::Right),
    );

    let body: Element<'a, Message> = match active {
        None => container(
            text("No terminal attached. Click '+ New' or type /terminal to open a PTY.")
                .size(12)
                .color(Color::from_rgb(0.65, 0.68, 0.74)),
        )
        .padding(12)
        .height(Length::Fixed(180.0))
        .into(),
        Some(tv) => {
            let is_running = tv.info.state == TerminalStateView::Running;
            let status_color = if is_running {
                Color::from_rgb(0.45, 0.85, 0.55)
            } else {
                Color::from_rgb(0.85, 0.65, 0.45)
            };
            let meta = row![
                text(&tv.info.cwd)
                    .size(11)
                    .font(Font::MONOSPACE)
                    .color(Color::from_rgb(0.7, 0.75, 0.82)),
                text(&tv.info.status_label).size(11).color(status_color),
                button(text("Ctrl-C").size(11))
                    .on_press_maybe(is_running.then(|| Message::TerminalCtrlC(tv.info.id.clone())))
                    .padding([2, 7]),
                button(text("Kill").size(11))
                    .on_press(Message::CloseTerminal(tv.info.id.clone()))
                    .padding([2, 7]),
            ]
            .spacing(10)
            .align_y(iced::Alignment::Center);

            let screen_text = if tv.text.is_empty() {
                "(waiting for PTY output...)"
            } else {
                tv.text.as_str()
            };
            let output = scrollable(
                container(
                    text(screen_text)
                        .size(12)
                        .font(Font::MONOSPACE)
                        .color(Color::from_rgb(0.90, 0.92, 0.95)),
                )
                .width(Length::Fill)
                .padding(8),
            )
            .height(Length::Fixed(150.0));

            let term_id = tv.info.id.clone();
            let input_row = row![
                text_input("Send command to PTY (Enter sends newline)…", input_value)
                    .id("terminal-input")
                    .on_input(Message::TerminalInputChanged)
                    .on_submit(Message::TerminalSendLine(term_id.clone()))
                    .size(12)
                    .font(Font::MONOSPACE)
                    .width(Length::Fill),
                button(text("Send").size(11))
                    .on_press_maybe(is_running.then_some(Message::TerminalSendLine(term_id)))
                    .padding([4, 10]),
            ]
            .spacing(6);

            column![meta, output, input_row].spacing(6).into()
        }
    };

    container(column![header, body].spacing(6))
        .padding(10)
        .width(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgb(0.08, 0.09, 0.11))),
            border: Border {
                color: Color::from_rgb(0.24, 0.27, 0.34),
                width: 1.0,
                radius: 6.0.into(),
            },
            ..Default::default()
        })
        .into()
}

fn short_shell(shell: &str) -> &str {
    shell.rsplit('/').next().unwrap_or(shell)
}
