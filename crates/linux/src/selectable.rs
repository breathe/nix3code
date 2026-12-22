//! Custom Iced 0.14 character-selectable text widget (`SelectableText`) built on Iced's native
//! `Paragraph` (`cosmic-text`) shaping, `hit_test`, and `Span::background` highlight rendering.
//!
//! Zero `unsafe` code. Supports rich styled spans (Markdown bold/code/links, unified diffs,
//! monospace code blocks), I-beam hover cursor, mouse-drag selection across any number of
//! widgets/cards, and `iced_test::Simulator` text selectors.

use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer;
use iced::advanced::text::{self, Paragraph as _};
use iced::advanced::widget::{self, Tree};
use iced::advanced::{Clipboard, Shell, Widget};
use iced::{
    Background, Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Size, mouse,
};

use crate::selection::{DocPos, StyledFragment, byte_to_char, split_fragments_for_selection};

/// Highlight background drawn behind selected character runs.
const SELECTION_BG: Color = Color::from_rgba(0.24, 0.48, 0.88, 0.45);

struct State<P: text::Paragraph> {
    paragraph: P,
    last_key: u64,
    last_width: f32,
}

impl<P: text::Paragraph> Default for State<P> {
    fn default() -> Self {
        Self {
            paragraph: P::default(),
            last_key: 0,
            last_width: -1.0,
        }
    }
}

/// A single logical line (which may soft-wrap across any number of visual lines) with
/// character-level mouse-drag selection and cross-message selection highlighting.
pub struct SelectableText<'a, Message, Theme = iced::Theme, Renderer = iced::Renderer>
where
    Renderer: text::Renderer<Font = Font>,
{
    item_idx: usize,
    base_offset: usize,
    fragments: Vec<StyledFragment>,
    plain_text: String,
    char_len: usize,
    selected_range: Option<(usize, usize)>,
    size: f32,
    default_color: Color,
    font: Font,
    dragging: bool,
    on_drag_start: Box<dyn Fn(DocPos, bool) -> Message + 'a>,
    on_drag_move: Box<dyn Fn(DocPos) -> Message + 'a>,
    on_drag_end: Box<dyn Fn() -> Message + 'a>,
    _theme: std::marker::PhantomData<Theme>,
    _renderer: std::marker::PhantomData<Renderer>,
}

impl<'a, Message, Theme, Renderer> SelectableText<'a, Message, Theme, Renderer>
where
    Renderer: text::Renderer<Font = Font>,
{
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        item_idx: usize,
        base_offset: usize,
        fragments: Vec<StyledFragment>,
        selected_range: Option<(usize, usize)>,
        size: f32,
        default_color: Color,
        font: Font,
        dragging: bool,
        on_drag_start: impl Fn(DocPos, bool) -> Message + 'a,
        on_drag_move: impl Fn(DocPos) -> Message + 'a,
        on_drag_end: impl Fn() -> Message + 'a,
    ) -> Self {
        let plain_text: String = fragments.iter().map(|f| f.text.as_str()).collect();
        let char_len = plain_text.chars().count();
        Self {
            item_idx,
            base_offset,
            fragments,
            plain_text,
            char_len,
            selected_range,
            size,
            default_color,
            font,
            dragging,
            on_drag_start: Box::new(on_drag_start),
            on_drag_move: Box::new(on_drag_move),
            on_drag_end: Box::new(on_drag_end),
            _theme: std::marker::PhantomData,
            _renderer: std::marker::PhantomData,
        }
    }

    fn cache_key(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.plain_text.hash(&mut h);
        self.selected_range.hash(&mut h);
        self.size.to_bits().hash(&mut h);
        self.fragments.len().hash(&mut h);
        h.finish()
    }

    fn build_paragraph<P: text::Paragraph<Font = Font>>(&self, max_width: f32) -> P {
        let split = split_fragments_for_selection(&self.fragments, self.selected_range);
        let spans: Vec<text::Span<'_, (), Font>> = split
            .iter()
            .map(|(frag, is_sel)| {
                let mut sp = text::Span::new(frag.text.as_str())
                    .size(Pixels(self.size))
                    .font(if frag.mono {
                        Font::MONOSPACE
                    } else {
                        self.font
                    })
                    .color(frag.color.unwrap_or(self.default_color))
                    .underline(frag.underline)
                    .strikethrough(frag.strikethrough);
                if *is_sel {
                    sp = sp.background(Background::Color(SELECTION_BG));
                }
                sp
            })
            .collect();

        P::with_spans(text::Text {
            content: spans.as_slice(),
            bounds: Size::new(max_width.max(1.0), f32::INFINITY),
            size: Pixels(self.size),
            line_height: text::LineHeight::default(),
            font: self.font,
            align_x: text::Alignment::Left,
            align_y: iced::alignment::Vertical::Top,
            shaping: text::Shaping::Auto,
            wrapping: text::Wrapping::WordOrGlyph,
        })
    }

    fn hit_char_offset<P: text::Paragraph<Font = Font>>(
        &self,
        paragraph: &P,
        local: Point,
    ) -> usize {
        if self.char_len == 0 {
            return 0;
        }
        if let Some(hit) = paragraph.hit_test(local) {
            return byte_to_char(&self.plain_text, hit.cursor()).min(self.char_len);
        }
        if local.x <= 2.0 { 0 } else { self.char_len }
    }
}

impl<'a, Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for SelectableText<'a, Message, Theme, Renderer>
where
    Renderer: text::Renderer<Font = Font>,
{
    fn tag(&self) -> widget::tree::Tag {
        widget::tree::Tag::of::<State<Renderer::Paragraph>>()
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State::<Renderer::Paragraph>::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Shrink,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State<Renderer::Paragraph>>();
        let max = limits.max();
        let key = self.cache_key();
        if state.last_key != key || (state.last_width - max.width).abs() > 0.5 {
            state.paragraph = self.build_paragraph(max.width);
            state.last_key = key;
            state.last_width = max.width;
        }
        let min = state.paragraph.min_bounds();
        let height = min.height.max(self.size * 1.25);
        layout::Node::new(limits.resolve(
            Length::Fill,
            Length::Shrink,
            Size::new(min.width, height),
        ))
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.text(None, layout.bounds(), &self.plain_text);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State<Renderer::Paragraph>>();
        let bounds = layout.bounds();

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(pos) = cursor.position_in(bounds) {
                    let ch = self.hit_char_offset(&state.paragraph, pos);
                    shell.publish((self.on_drag_start)(
                        DocPos {
                            item_idx: self.item_idx,
                            char_offset: self.base_offset + ch,
                        },
                        false,
                    ));
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) if self.dragging => {
                if let Some(pos) = cursor.position_in(bounds) {
                    let ch = self.hit_char_offset(&state.paragraph, pos);
                    shell.publish((self.on_drag_move)(DocPos {
                        item_idx: self.item_idx,
                        char_offset: self.base_offset + ch,
                    }));
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) if self.dragging => {
                shell.publish((self.on_drag_end)());
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Text
        } else {
            mouse::Interaction::None
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State<Renderer::Paragraph>>();
        let bounds = layout.bounds();
        renderer.fill_paragraph(
            &state.paragraph,
            bounds.position(),
            self.default_color,
            *viewport,
        );
    }
}

impl<'a, Message, Theme, Renderer> From<SelectableText<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: text::Renderer<Font = Font> + 'a,
{
    fn from(w: SelectableText<'a, Message, Theme, Renderer>) -> Self {
        Self::new(w)
    }
}
