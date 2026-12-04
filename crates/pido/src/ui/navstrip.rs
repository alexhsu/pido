//! The navigation strip between the sidebar and the transcript: one tick per
//! user prompt, sitting as a compact ruler centered on the pane's vertical
//! middle (the reference design — ticks do not spread over the full height).
//! The tick for the prompt at the viewport's top row is drawn in the info
//! color; hovering a tick grows it (an eased width animation) and shows a
//! preview card — bold first line, muted body — beside the ruler; clicking
//! jumps to the prompt.
//!
//! Ticks are painted on a canvas instead of laid out as elements so a
//! session with hundreds of prompts stays one paint pass — the ruler
//! subsamples (every k-th prompt) when even the compact block would
//! overflow. All of the geometry math is pure and unit-tested here; the
//! painted result is published on the slot's `TranscriptScroll` entity for
//! the mouse handlers and the preview, per the no-view-read-in-paint rule.

use std::rc::Rc;

use ely_gpui_component::theme::ActiveTheme;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Entity, InteractiveElement, IntoElement, MouseMoveEvent,
    ParentElement, Pixels, StatefulInteractiveElement, Styled, canvas, div, fill, point, px, size,
};

use crate::state::{AppState, TranscriptItem};
use crate::ui::app::PidoApp;

/// The strip's width in logical pixels.
pub const STRIP_WIDTH: f32 = 22.0;
/// Tick bars share a left edge; longer bars grow rightward, toward the
/// transcript.
const BAR_LEFT_INSET: f32 = 4.0;
const BAR_HEIGHT: f32 = 2.0;
/// Resting length; the current (viewport-top) tick is slightly longer and
/// info-tinted; the hovered one eases out to the full length.
const BAR_SHORT: f32 = 10.0;
const BAR_ACTIVE: f32 = 12.0;
const BAR_LONG: f32 = 18.0;
/// The fixed distance between ticks: the ruler is a compact centered
/// block, not a spread across the pane.
const GAP: f32 = 10.0;
/// How fast hover width eases toward its target (per second); the tick
/// visually settles in ~200ms.
const ANIM_RATE: f32 = 14.0;
const PREVIEW_WIDTH: f32 = 280.0;
/// Rough height of the preview card, used to keep it in view.
const PREVIEW_HEIGHT: f32 = 84.0;
/// Character caps for the preview's title and body lines.
const TITLE_CHARS: usize = 48;
const BODY_CHARS: usize = 120;

/// Where one tick goes: drawn tick `i` sits centered in a fixed-gap block
/// that is itself centered on the strip's height, and stands for anchor
/// `i * k` (`k` is 1 unless the ruler subsampled).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StripLayout {
    /// Top of the tick block within the strip.
    origin_y: f32,
    gap: f32,
    k: usize,
    drawn: usize,
}

impl StripLayout {
    /// A fixed-gap centered block for `count` ticks across `height` px,
    /// subsampling once the block would overflow. `None` when there is
    /// nothing to draw or the strip has no height yet.
    pub fn layout(height: f32, count: usize) -> Option<Self> {
        if height < GAP * 3.0 || count == 0 {
            return None;
        }
        let k = ((count as f32 * GAP) / height).ceil().max(1.0) as usize;
        let drawn = count.div_ceil(k);
        let block = drawn as f32 * GAP;
        Some(Self {
            origin_y: ((height - block) / 2.0).max(0.0),
            gap: GAP,
            k,
            drawn,
        })
    }

    /// The strip-relative y of drawn tick `i`'s center.
    pub fn tick_y(&self, i: usize) -> f32 {
        self.origin_y + self.gap * (i as f32 + 0.5)
    }

    /// The transcript anchor drawn tick `i` stands for.
    pub fn anchor_of(&self, i: usize, count: usize) -> usize {
        i.saturating_mul(self.k).min(count.saturating_sub(1))
    }

    /// The drawn tick under a strip-relative y, if the pointer is anywhere
    /// near the block: bare gaps between ticks resolve to the nearest tick,
    /// but the empty space above and below the centered block hovers
    /// nothing.
    pub fn tick_at_y(&self, y: f32) -> Option<usize> {
        let rel = y - self.origin_y;
        let block = self.gap * self.drawn as f32;
        if rel < -GAP || rel > block + GAP {
            return None;
        }
        let i = (rel / self.gap).floor() as isize;
        Some(i.clamp(0, self.drawn as isize - 1) as usize)
    }
}

/// The eased width a tick is growing toward.
pub fn target_width(hovered: bool, active: bool) -> f32 {
    if hovered {
        BAR_LONG
    } else if active {
        BAR_ACTIVE
    } else {
        BAR_SHORT
    }
}

/// The strip's painted geometry, published each frame from the canvas's
/// prepaint: hit-testing needs the strip's origin in window coordinates,
/// and the preview needs the height to keep itself in view.
#[derive(Debug, Clone, Copy)]
pub struct PaintedNav {
    pub layout: StripLayout,
    /// The strip's top edge in window coordinates.
    pub top: f32,
    /// The strip's painted height in logical px (the main pane's height).
    pub height: f32,
}

/// The transcript indices of the user prompts, in order — the ticks'
/// anchors. Prompts never fold, so every anchor is always jumpable.
pub fn nav_anchors(items: &[TranscriptItem]) -> Vec<usize> {
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(item, TranscriptItem::User { .. }))
        .map(|(ix, _)| ix)
        .collect()
}

/// Which anchor the viewport's top row belongs to: the last prompt at or
/// above it. A top row before the first prompt (banners, notices) lights
/// the first tick.
pub fn current_anchor(anchors: &[usize], top_row: usize) -> usize {
    anchors
        .partition_point(|&ix| ix <= top_row)
        .saturating_sub(1)
}

/// Cut a flattened string to `max` chars on char boundaries, with an
/// ellipsis when trimmed.
fn clamp_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

/// The preview card's two lines: the prompt's first line as the bold title,
/// everything after it (whitespace flattened) as the muted body.
pub fn preview_parts(text: &str) -> (String, Option<String>) {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let title = lines.next().map(|l| clamp_chars(l, TITLE_CHARS));
    let rest = lines.collect::<Vec<_>>().join(" ");
    let body = (!rest.is_empty()).then(|| clamp_chars(&rest, BODY_CHARS));
    (title.unwrap_or_default(), body)
}

/// The strip itself: a 22px column left of the transcript. `None` when the
/// slot has no live transcript to navigate (non-live slot, empty
/// conversation) — the pane then keeps its full width.
pub fn render(
    state: &Entity<AppState>,
    view: &Entity<PidoApp>,
    app: &mut PidoApp,
    cx: &App,
) -> Option<AnyElement> {
    let scroll = app.slot().transcript_scroll.clone()?;
    let list = app.slot().transcript_list.clone()?;
    let (anchors, visible) = {
        let s = state.read(cx);
        let anchors = Rc::new(nav_anchors(&s.transcript));
        if anchors.is_empty() {
            return None;
        }
        let visible = Rc::new(s.visible_rows());
        (anchors, visible)
    };

    let strip = div()
        .id("nav-strip")
        .flex_none()
        .w(px(STRIP_WIDTH))
        .h_full()
        .cursor_pointer()
        // The canvas carries no content: without an explicit size its
        // default style lays out at 0x0 and the closures never see bounds.
        .child(
            canvas(
                {
                    // Prepaint: the bounds are known here, so publish the
                    // painted geometry for hit-testing (no notify — this
                    // runs every frame), work out the active tick, and step
                    // the hover-width easing. While any width is still
                    // traveling, request another frame so the animation
                    // plays out; input alone would not repaint.
                    let anchors = anchors.clone();
                    let visible = visible.clone();
                    let list = list.clone();
                    let publish = scroll.clone();
                    let scroll = scroll.clone();
                    move |bounds: Bounds<Pixels>, window, cx| {
                        let height = f32::from(bounds.size.height);
                        let layout = StripLayout::layout(height, anchors.len());
                        let now = std::time::Instant::now();
                        // Pinned to the bottom, the list reports one past
                        // the end as its scroll top; that "row" is the last
                        // one.
                        let active = layout.as_ref().and_then(|_| {
                            let top = list
                                .logical_scroll_top()
                                .item_ix
                                .min(visible.len().saturating_sub(1));
                            visible.get(top).map(|&row| current_anchor(&anchors, row))
                        });
                        let hover = scroll.read(cx).nav_hover;
                        let mut widths = Vec::new();
                        let mut animating = false;
                        if let Some(layout) = layout {
                            publish.update(cx, |scroll, _| {
                                scroll.nav = Some(PaintedNav {
                                    layout,
                                    top: f32::from(bounds.origin.y),
                                    height,
                                });
                                if scroll.nav_widths.len() != layout.drawn {
                                    // A rebuilt ruler starts settled; only
                                    // hover changes animate.
                                    scroll.nav_widths.clear();
                                    scroll.nav_widths.resize(layout.drawn, 0.0);
                                    for (i, w) in scroll.nav_widths.iter_mut().enumerate() {
                                        *w = target_width(hover == Some(i), active == Some(i));
                                    }
                                    scroll.nav_anim_last = None;
                                }
                                let dt = scroll
                                    .nav_anim_last
                                    .map_or(0.0, |t| now.duration_since(t).as_secs_f32());
                                scroll.nav_anim_last = Some(now);
                                for (i, w) in scroll.nav_widths.iter_mut().enumerate() {
                                    let target = target_width(hover == Some(i), active == Some(i));
                                    let diff = target - *w;
                                    if diff.abs() < 0.5 {
                                        *w = target;
                                    } else {
                                        *w += diff * (1.0 - (-dt * ANIM_RATE).exp());
                                        animating = true;
                                    }
                                }
                            });
                            widths = scroll.read(cx).nav_widths.clone();
                        }
                        if animating {
                            window.request_animation_frame();
                        }
                        (layout, widths, active)
                    }
                },
                {
                    let scroll = scroll.clone();
                    move |bounds: Bounds<Pixels>,
                          (layout, widths, active): (
                        Option<StripLayout>,
                        Vec<f32>,
                        Option<usize>,
                    ),
                          window,
                          cx| {
                        let Some(layout) = layout else {
                            return;
                        };
                        let theme = cx.theme();
                        let (fg, fg_subtle, info) =
                            (theme.colors.fg, theme.colors.fg_subtle, theme.colors.info);
                        let hover = scroll.read(cx).nav_hover;
                        let left = f32::from(bounds.left()) + BAR_LEFT_INSET;
                        for i in 0..layout.drawn {
                            let len = widths.get(i).copied().unwrap_or(BAR_SHORT);
                            let color = if Some(i) == active {
                                info
                            } else if Some(i) == hover {
                                fg
                            } else {
                                fg_subtle
                            };
                            let bar = Bounds {
                                origin: point(px(left), px(layout.tick_y(i) - BAR_HEIGHT / 2.0)),
                                size: size(px(len), px(BAR_HEIGHT)),
                            };
                            window.paint_quad(fill(bar, color).corner_radii(px(BAR_HEIGHT / 2.0)));
                        }
                    }
                },
            )
            .size_full(),
        )
        .on_hover({
            // Leaving the strip retires the preview; entering is handled by
            // the move handler, which knows which tick was entered.
            let scroll = scroll.clone();
            move |hovering, _window, cx| {
                if !hovering {
                    scroll.update(cx, |scroll, cx| {
                        if scroll.nav_hover.take().is_some() {
                            cx.notify();
                        }
                    });
                }
            }
        })
        .on_mouse_move({
            let scroll = scroll.clone();
            move |event: &MouseMoveEvent, _window, cx| {
                scroll.update(cx, |scroll, cx| {
                    let Some(nav) = &scroll.nav else {
                        return;
                    };
                    let y = f32::from(event.position.y) - nav.top;
                    let ix = nav.layout.tick_at_y(y);
                    if scroll.nav_hover != ix {
                        scroll.nav_hover = ix;
                        cx.notify();
                    }
                });
            }
        })
        .on_click({
            let scroll = scroll.clone();
            let view = view.clone();
            move |event: &ClickEvent, _window, cx| {
                let clicked = {
                    let scroll = scroll.read(cx);
                    scroll.nav.as_ref().and_then(|nav| {
                        let drawn = nav
                            .layout
                            .tick_at_y(f32::from(event.position().y) - nav.top)?;
                        Some(nav.layout.anchor_of(drawn, anchors.len()))
                    })
                };
                let Some(anchor_ix) = clicked else {
                    return;
                };
                let ix = anchors[anchor_ix];
                view.update(cx, |app, cx| app.jump_to_anchor(ix, cx));
            }
        });
    Some(strip.into_any_element())
}

/// The hover preview: a card floating right of the hovered tick — bold
/// first line, muted body. Reads the same painted geometry the mouse
/// handlers use, so it is a frame behind the strip — invisible at human
/// pace. Rendered as the main pane's last child so it paints over the
/// transcript.
pub fn render_preview(state: &Entity<AppState>, app: &mut PidoApp, cx: &App) -> Option<AnyElement> {
    let scroll = app.slot().transcript_scroll.clone()?;
    let (nav, hover) = {
        let s = scroll.read(cx);
        let nav = s.nav;
        let hover = s.nav_hover;
        (nav?, hover?)
    };
    log::info!(
        "nav preview: hover={:?} origin={}",
        hover,
        nav.layout.origin_y
    );
    let s = state.read(cx);
    let anchors = nav_anchors(&s.transcript);
    let ix = nav.layout.anchor_of(hover, anchors.len());
    let text = match s.transcript.get(anchors[ix]) {
        Some(TranscriptItem::User { text, .. }) => text.as_ref(),
        _ => return None,
    };
    let (title, body) = preview_parts(text);
    if title.is_empty() && body.is_none() {
        return None;
    }
    let y = nav.layout.tick_y(hover);
    let top = (y - PREVIEW_HEIGHT / 2.0).clamp(4.0, (nav.height - PREVIEW_HEIGHT - 4.0).max(4.0));
    let theme = cx.theme();
    Some(
        div()
            .absolute()
            .left(px(STRIP_WIDTH + 12.0))
            .top(px(top))
            .w(px(PREVIEW_WIDTH))
            .rounded_lg()
            .border_1()
            .border_color(theme.colors.border)
            .bg(theme.colors.surface)
            .shadow_lg()
            .px_3()
            .py_2()
            .child(
                div()
                    .truncate()
                    .text_size(px(13.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.colors.fg)
                    .child(title),
            )
            .children(body.map(|body| {
                div()
                    .mt_1()
                    .text_size(px(12.))
                    .text_color(theme.colors.fg_muted)
                    .child(body)
            }))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_at(items: &mut Vec<TranscriptItem>, ix: usize) {
        items.insert(
            ix,
            TranscriptItem::User {
                text: "prompt".into(),
                time: None,
                images: Vec::new(),
            },
        );
    }

    #[test]
    fn anchors_are_user_rows_only() {
        let mut items: Vec<TranscriptItem> = Vec::new();
        user_at(&mut items, 0);
        items.push(TranscriptItem::Notice {
            kind: crate::state::NoticeKind::Info,
            text: "n".into(),
        });
        user_at(&mut items, 2);
        items.push(TranscriptItem::Turn {
            started: std::time::Instant::now(),
            took: None,
        });
        user_at(&mut items, 4);
        assert_eq!(nav_anchors(&items), vec![0, 2, 4]);
        assert!(nav_anchors(&[]).is_empty());
    }

    #[test]
    fn layout_centers_a_fixed_gap_block() {
        // 5 ticks at GAP=10 form a 50px block, centered on 500px.
        let layout = StripLayout::layout(500.0, 5).expect("layout");
        assert_eq!(layout.drawn, 5);
        assert_eq!(layout.k, 1);
        assert!((layout.origin_y - 225.0).abs() < 1e-6);
        assert!((layout.tick_y(0) - 230.0).abs() < 1e-6);
        assert!((layout.tick_y(4) - 270.0).abs() < 1e-6);
        // Hit-testing resolves bare gaps to the nearest tick, but the wide
        // empty space outside the block hovers nothing.
        assert_eq!(layout.tick_at_y(230.0), Some(0));
        assert_eq!(layout.tick_at_y(269.0), Some(4));
        assert_eq!(layout.tick_at_y(10_000.0), None);
        assert_eq!(layout.tick_at_y(0.0), None);
        // Within one gap of the block, the ends still respond.
        assert_eq!(layout.tick_at_y(215.0), Some(0));
        assert_eq!(layout.tick_at_y(285.0), Some(4));
    }

    #[test]
    fn layout_subsamples_dense_rulers() {
        // 60 ticks at GAP=10 need 600px; in 100px only every 6th fits.
        let layout = StripLayout::layout(100.0, 60).expect("layout");
        assert_eq!(layout.k, 6);
        assert_eq!(layout.drawn, 10);
        assert!((layout.origin_y - 0.0).abs() < 1e-6);
        assert_eq!(layout.anchor_of(0, 60), 0);
        assert_eq!(layout.anchor_of(9, 60), 54);
        // A drawn tick never points past the last anchor.
        assert_eq!(layout.anchor_of(usize::MAX, 58), 57);
        assert!(StripLayout::layout(0.0, 5).is_none());
        assert!(StripLayout::layout(500.0, 0).is_none());
    }

    #[test]
    fn target_width_layers_hover_over_active() {
        assert_eq!(target_width(false, false), BAR_SHORT);
        assert_eq!(target_width(false, true), BAR_ACTIVE);
        assert_eq!(target_width(true, false), BAR_LONG);
        assert_eq!(target_width(true, true), BAR_LONG);
    }

    #[test]
    fn current_anchor_tracks_viewport_top() {
        let anchors = vec![3usize, 10, 20];
        assert_eq!(current_anchor(&anchors, 0), 0);
        assert_eq!(current_anchor(&anchors, 3), 0);
        assert_eq!(current_anchor(&anchors, 9), 0);
        assert_eq!(current_anchor(&anchors, 10), 1);
        assert_eq!(current_anchor(&anchors, 99), 2);
        assert_eq!(current_anchor(&[], 5), 0);
    }

    #[test]
    fn preview_parts_split_title_and_body() {
        assert_eq!(preview_parts("冒烟没问题"), ("冒烟没问题".into(), None));
        assert_eq!(
            preview_parts("  冒烟没问题\n\n好——冒烟通过，开始收尾：\n分主题提交"),
            (
                "冒烟没问题".into(),
                Some("好——冒烟通过，开始收尾： 分主题提交".into())
            )
        );
        let long = "字".repeat(TITLE_CHARS + 10);
        let (title, body) = preview_parts(&long);
        assert_eq!(title.chars().count(), TITLE_CHARS + 1); // + the ellipsis
        assert!(title.ends_with('…'));
        assert_eq!(body, None);
        assert_eq!(preview_parts("").0, "");
    }
}
