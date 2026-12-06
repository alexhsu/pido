use gpui::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, TestAppContext,
    VisualTestContext, Window, div, point, prelude::*, px,
};

use crate::{code::CodeBlock, documents::MarkdownRenderer, theme::Theme};

fn long_line() -> SharedString {
    "a".repeat(600).into()
}

/// A block pinned to a pane far narrower than its longest line.
struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().w(px(400.)).child(CodeBlock::new("code", long_line()))
    }
}

/// A frame late, per the scroll handle's own measure.
fn settled(cx: &mut VisualTestContext) {
    for _ in 0..3 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
}

#[gpui::test]
fn a_wide_block_shows_its_bar(cx: &mut TestAppContext) {
    cx.update(Theme::init);
    let (_, cx) = cx.add_window_view(|_, _| Host);
    settled(cx);
    let thumb = cx
        .debug_bounds("scrollbar-thumb")
        .expect("a wide block draws its bar");
    assert!(thumb.size.width < px(400.), "thumb shares the track");
}

#[gpui::test]
fn a_horizontal_wheel_moves_the_bar(cx: &mut TestAppContext) {
    cx.update(Theme::init);
    let (_, cx) = cx.add_window_view(|_, _| Host);
    settled(cx);
    let before = cx
        .debug_bounds("scrollbar-thumb")
        .expect("a wide block draws its bar");
    cx.simulate_event(gpui::ScrollEvent {
        position: point_of(&before),
        // A negative x pans right, as a tilt or shift wheel does.
        delta: gpui::ScrollDelta::Lines(gpui::point(-3., 0.)),
        ..Default::default()
    });
    settled(cx);
    let after = cx
        .debug_bounds("scrollbar-thumb")
        .expect("the bar stays after a wheel");
    assert!(
        after.left() > before.left(),
        "the thumb moves with the wheel"
    );
}

fn point_of(bounds: &gpui::Bounds<gpui::Pixels>) -> gpui::Point<gpui::Pixels> {
    gpui::point(
        bounds.left() + bounds.size.width / 2.,
        bounds.top() + bounds.size.height / 2.,
    )
}

/// The bare structure behind the block: a pane, a tracked box, a nowrap
/// line held out of the flex's give. The flag drops the scroll overflow,
/// to tell the scroll container's rule from the flex's give apart.
struct Bare(bool, ScrollHandle);

impl Render for Bare {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let mut scroller = div().id("code").flex().w_full().min_w_0();
        if self.0 {
            scroller = scroller.overflow_x_scroll();
        }
        div().w(px(400.)).h(px(40.)).relative().child(
            scroller
                .track_scroll(&self.1)
                .whitespace_nowrap()
                .child(div().flex_shrink_0().child(long_line())),
        )
    }
}

#[gpui::test]
fn a_tracked_box_overflows_to_its_handle(cx: &mut TestAppContext) {
    for scrolls in [false, true] {
        cx.update(Theme::init);
        let (view, cx) = cx.add_window_view(move |_, _| Bare(scrolls, ScrollHandle::new()));
        settled(cx);
        let (bounds, reach, child) = cx.update(|_, app| {
            let handle = &view.read(app).1;
            (
                handle.bounds(),
                handle.max_offset().x,
                handle.bounds_for_item(0).map(|b| b.size.width),
            )
        });
        assert_eq!(bounds.size.width, px(400.), "box bounds {bounds:?}");
        assert!(
            child.is_some_and(|width| width > px(400.)),
            "scrolls={scrolls} the line keeps its width: {child:?}"
        );
        if scrolls {
            assert!(reach > px(0.), "the box reports {reach} to scroll");
        }
    }
}

/// The block as a message draws it: inside the body's selection.
struct Selected;

impl Render for Selected {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().w(px(400.)).child(
            MarkdownRenderer::new("md", format!("```sh\n{}\n```", long_line()))
                .selectable(|_, _, _| {})
                .selectable_code(|id, language, code, select| {
                    CodeBlock::new(id, code)
                        .when_some(language, |block, language| block.language(language))
                        .select(select.clone())
                        .into_any_element()
                })
                .into_any_element(),
        )
    }
}

#[gpui::test]
fn a_drag_past_the_edge_pans_the_code(cx: &mut TestAppContext) {
    cx.update(Theme::init);
    let (_, cx) = cx.add_window_view(|_, _| Selected);
    settled(cx);
    let box_ = cx.debug_bounds("code-box").expect("the code box");
    let thumb_before = cx
        .debug_bounds("scrollbar-thumb")
        .expect("a wide block draws its bar")
        .left();

    // A drag from inside the line out past the box's right edge; the view
    // chases it frame by frame until the line runs out.
    let out = point(box_.right() + px(60.), box_.top() + px(12.));
    cx.simulate_mouse_down(
        box_.origin + point(px(30.), px(12.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(out, Some(MouseButton::Left), Modifiers::none());
    cx.run_until_parked();
    let thumb_after = cx
        .debug_bounds("scrollbar-thumb")
        .expect("the bar stays under the drag")
        .left();
    assert!(
        thumb_after > thumb_before,
        "the view pans with the drag: {} -> {}",
        thumb_before,
        thumb_after
    );
    cx.simulate_mouse_up(out, MouseButton::Left, Modifiers::none());
}
