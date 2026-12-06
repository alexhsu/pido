use std::rc::Rc;

use gpui::{
    App, Axis, Bounds, DispatchPhase, ElementId, InteractiveElement, IntoElement, MouseMoveEvent,
    ParentElement, Pixels, Point, RenderOnce, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, canvas, div, point, prelude::*, px,
    relative,
};

use crate::{
    buttons::{Button, ButtonVariant, CopyButton, IconButton},
    documents::CodeSelect,
    editor::{code_colors, stack},
    forms::Run,
    layout::{Scrollbar, on_axis},
    primitives::{Disclosure, IconName},
    theme::{ActiveTheme, ControlSize, Radius, TextSize},
};

/// Lines a block shows before it folds.
const FOLD_AFTER: usize = 14;

/// Pans `chaser` toward `at` past `bounds`' edge, and the drag with it; true
/// when it moved.
fn chase_drag(
    select: &CodeSelect,
    chaser: &ScrollHandle,
    bounds: Bounds<Pixels>,
    at: Point<Pixels>,
    cx: &mut App,
) -> bool {
    let edge = px(28.);
    let over = if at.x > bounds.right() - edge {
        at.x - (bounds.right() - edge)
    } else if at.x < bounds.left() + edge {
        at.x - (bounds.left() + edge)
    } else {
        return false;
    };
    let step = over.clamp(-edge, edge);
    let offset = chaser.offset();
    let next = (offset.x - step).max(-chaser.max_offset().x).min(px(0.));
    if next == offset.x {
        return false;
    }
    chaser.set_offset(point(next, offset.y));
    // The text moved under a still pointer; the drag reaches with it.
    select.drag_to(at, cx);
    true
}

/// Where `code` folds after `lines`: the byte end of the lines kept, when there are more.
pub(crate) fn fold_at(code: &str, lines: usize) -> Option<usize> {
    code.match_indices('\n')
        .nth(lines.checked_sub(1)?)
        .map(|(at, _)| at)
        .filter(|at| code[at + 1..].contains(|c: char| !c.is_whitespace()))
}

/// Code in a message: its language, a copy button, and the owner's download, run and apply; long code folds to a few lines until opened.
///
/// ```
/// use ely_chat::CodeBlock;
///
/// let code = CodeBlock::new("code", "fn main() {}").language("rust").on_apply(|_, _| {});
/// ```
#[derive(IntoElement)]
pub struct CodeBlock {
    id: ElementId,
    code: SharedString,
    language: Option<SharedString>,
    on_download: Option<Run>,
    on_run: Option<Run>,
    on_apply: Option<Run>,
    select: Option<CodeSelect>,
}

impl CodeBlock {
    /// A block under `id` of `code`.
    pub fn new(id: impl Into<ElementId>, code: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            code: code.into(),
            language: None,
            on_download: None,
            on_run: None,
            on_apply: None,
            select: None,
        }
    }

    /// Joins the block to the body's pointer selection, as the `code`
    /// hand-off gave; without it the pointer misses the block.
    pub fn select(mut self, select: CodeSelect) -> Self {
        self.select = Some(select);
        self
    }

    /// The language named in its header, such as `rust`; `code` unless set.
    pub fn language(mut self, language: impl Into<SharedString>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Offers to save the code as a file.
    pub fn on_download(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_download = Some(Rc::new(handler));
        self
    }

    /// Offers to run the code.
    pub fn on_run(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_run = Some(Rc::new(handler));
        self
    }

    /// Puts the code where it belongs, such as into the open file.
    pub fn on_apply(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_apply = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for CodeBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let open = window.use_keyed_state((self.id.clone(), "open"), cx, |_, _| false);
        let opened = *open.read(cx);
        // The pan outlives the frame: a stream redraws the block every
        // token, and a fresh handle would throw a reader back to the left.
        let code_scroll = window
            .use_keyed_state((self.id.clone(), "code-scroll"), cx, |_, _| {
                ScrollHandle::new()
            })
            .read(cx)
            .clone();
        let code = self.code.trim_end_matches('\n').to_string();
        let fold = fold_at(&code, FOLD_AFTER).filter(|_| !opened);
        let hidden = fold.map(|at| code[at..].lines().count() - 1);
        let shown = fold.map_or(code.as_str(), |at| &code[..at]).to_string();
        // The selection's highlight lays under the syntax's, so a drag
        // colors code bytes as it does prose; a folded block selects by
        // the lines it shows.
        let over = self
            .select
            .as_ref()
            .map_or(Vec::new(), |select| select.over(&shown, cx));
        let styles = stack(code_colors(&shown, cx).into_iter().chain(over).collect());
        // The laid-out text joins the body's selection, so a drag over the
        // block lands on its bytes and a copy carries them.
        let drawn = StyledText::new(shown.clone()).with_highlights(styles);
        if let Some(select) = &self.select {
            select.fill(&shown, drawn.layout().clone(), cx);
        }
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let action = |key: &str, icon: IconName, tip: &'static str, run: Option<Run>| {
            run.map(|run| {
                IconButton::new((self.id.clone(), key.to_string()), icon)
                    .variant(ButtonVariant::Ghost)
                    .size(ControlSize::Sm)
                    .tooltip(tip)
                    .on_click(move |_, window, cx| run(window, cx))
            })
        };
        let lines = code.lines().count();
        let toggle = open.clone();
        div()
            .flex()
            .flex_col()
            .rounded(theme.radius(Radius::Md))
            .border_1()
            .border_color(colors.border)
            .bg(colors.sunken)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .pl_3()
                    .pr_1()
                    .py_0p5()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex_1()
                            .text_size(theme.text_size(TextSize::Xs))
                            .text_color(colors.fg_subtle)
                            .child(self.language.clone().unwrap_or_else(|| "code".into())),
                    )
                    .children(action("run", IconName::Play, "Run", self.on_run))
                    .children(action("apply", IconName::Check, "Apply", self.on_apply))
                    .children(action(
                        "download",
                        IconName::Download,
                        "Download",
                        self.on_download,
                    ))
                    .child(CopyButton::new((self.id.clone(), "copy"), code.clone())),
            )
            // A wide line pans side to side; its bar shows whenever lines
            // overflow, and the wheel stays with the body the block sits in.
            .child(
                div()
                    .relative()
                    .child(on_axis(
                        div()
                            .id((self.id.clone(), "code"))
                            .debug_selector(|| "code-box".into())
                            // Blocks cap a child at the box's width, so
                            // the line never overflows; only flex keeps
                            // it wide enough to scroll.
                            .flex()
                            .w_full()
                            .min_w_0()
                            .overflow_x_scroll()
                            .track_scroll(&code_scroll)
                            .px_3()
                            .py_2()
                            .font_family(theme.mono_family.clone())
                            .text_size(theme.text_size(TextSize::Sm))
                            .line_height(relative(1.55))
                            .text_color(colors.syntax.variable)
                            .whitespace_nowrap()
                            // The line shrinks back to the box unless held
                            // out of the flex's give.
                            .child(div().flex_shrink_0().child(drawn)),
                    ))
                    .child(Scrollbar::new(
                        (self.id.clone(), "hbar"),
                        &code_scroll,
                        Axis::Horizontal,
                    ))
                    // While a drag extends past the box's edge, the code
                    // chases the pointer; a still pointer keeps panning,
                    // frame by frame, and the selection goes with it.
                    .when_some(self.select.clone(), |area, select| {
                        let chaser = code_scroll.clone();
                        area.child(canvas(
                            |_, _, _| {},
                            move |bounds, (), window, cx| {
                                if !select.dragging(cx) || bounds.size.width <= px(0.) {
                                    return;
                                }
                                // A pointer gliding out while nothing
                                // repaints still pans the box: take the next
                                // move straight from the window. The drag's
                                // own notify redraws, and the chase below
                                // then keeps the frames going.
                                window.on_mouse_event({
                                    let (select, chaser) = (select.clone(), chaser.clone());
                                    move |event: &MouseMoveEvent, phase, _window, cx| {
                                        if phase == DispatchPhase::Bubble {
                                            chase_drag(
                                                &select,
                                                &chaser,
                                                bounds,
                                                event.position,
                                                cx,
                                            );
                                        }
                                    }
                                });
                                // And a pointer resting outside keeps
                                // panning, frame by frame.
                                if chase_drag(&select, &chaser, bounds, window.mouse_position(), cx)
                                {
                                    window.request_animation_frame();
                                }
                            },
                        ))
                    }),
            )
            .when(lines > FOLD_AFTER, |block| {
                block.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1()
                        .py_0p5()
                        .border_t_1()
                        .border_color(colors.border)
                        .child(
                            Button::new(
                                (self.id.clone(), "fold"),
                                match hidden {
                                    Some(hidden) => format!("Show {hidden} more lines"),
                                    None => "Show less".to_string(),
                                },
                            )
                            .variant(ButtonVariant::Ghost)
                            .size(ControlSize::Sm)
                            .on_click(move |_, _, cx| {
                                toggle.update(cx, |open, cx| {
                                    *open = !*open;
                                    log::info!("code block: open {open}");
                                    cx.notify();
                                })
                            }),
                        )
                        .child(Disclosure::new((self.id.clone(), "chevron"), opened)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::fold_at;

    #[test]
    fn long_code_folds_after_its_lines() {
        assert_eq!(fold_at("a\nb\nc", 2), Some(3));
        assert_eq!(fold_at("a\nb", 2), None, "two lines fit");
        assert_eq!(
            fold_at("a\nb\n\n", 2),
            None,
            "blank lines past the fold do not count"
        );
        assert_eq!(fold_at("a", 0), None);
    }
}
