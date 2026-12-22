//! Thin custom `iced::advanced::Widget` wrapper that observes its child's laid-out height and
//! emits a callback when the measured height differs from the previously reported value.
//! Used to feed real wrapped Markdown/diff heights back into [`crate::virtual_list::VirtualTimeline`].

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::widget::{self, Tree};
use iced::advanced::{Clipboard, Shell, Widget};
use iced::{Element, Event, Length, Rectangle, Size, mouse};

/// Minimum pixel difference before emitting a new measurement message (prevents sub-pixel loops).
const REPORT_THRESHOLD: f32 = 1.0;

#[derive(Default)]
struct MeasureState {
    last_measured: f32,
    last_reported: Option<f32>,
}

/// Wraps a child element and invokes `on_measure(index, height)` whenever its laid-out height
/// changes by more than 1 logical pixel.
pub struct MeasureHeight<'a, Message, Theme = iced::Theme, Renderer = iced::Renderer> {
    index: usize,
    content: Element<'a, Message, Theme, Renderer>,
    on_measure: Box<dyn Fn(usize, f32) -> Message + 'a>,
}

impl<'a, Message, Theme, Renderer> MeasureHeight<'a, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    pub fn new(
        index: usize,
        content: impl Into<Element<'a, Message, Theme, Renderer>>,
        on_measure: impl Fn(usize, f32) -> Message + 'a,
    ) -> Self {
        Self {
            index,
            content: content.into(),
            on_measure: Box::new(on_measure),
        }
    }
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for MeasureHeight<'a, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<MeasureState>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(MeasureState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let state = tree.state.downcast_mut::<MeasureState>();
        state.last_measured = node.size().height;
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let state = tree.state.downcast_mut::<MeasureState>();
        let measured = layout.bounds().height.max(state.last_measured);
        if measured > 0.0
            && state
                .last_reported
                .is_none_or(|prev| (prev - measured).abs() >= REPORT_THRESHOLD)
        {
            state.last_reported = Some(measured);
            shell.publish((self.on_measure)(self.index, measured));
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: iced::Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<MeasureHeight<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(w: MeasureHeight<'a, Message, Theme, Renderer>) -> Self {
        Self::new(w)
    }
}
