//! The composer: Ely's PromptInput wired to prompt/steer/stop, offering
//! `/` commands and `@` file mentions, with a single model pill on the right
//! of the tool row and a stats line beneath.
//!
//! Spacing and the centered column width come from Ely's `ChatContainer`.

use ely_gpui_component::buttons::{ButtonVariant, IconButton};
use ely_gpui_component::chat::{
    Attachment, AttachmentButton, AttachmentChip, PromptInput, VoiceWaveform,
};
use ely_gpui_component::forms::{Choice, Paste};
use ely_gpui_component::menus::{DropdownMenu, Menu, MenuItem};
use ely_gpui_component::primitives::IconName;
use ely_gpui_component::theme::ActiveTheme;
use gpui::{
    AnyElement, App, ClipboardEntry, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder,
    px, relative,
};

use crate::i18n;
use crate::state::level_slug;
use crate::state::{AppState, QueueChoice};
use crate::ui::app::PidoApp;
use crate::voice;

/// Render the composer block. While the agent runs, Enter sends a steering
/// message and a separate stop button aborts the run.
pub fn render(state: &Entity<AppState>, app: &mut PidoApp, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let colors = theme.colors.clone();
    let s = state.read(cx);
    let streaming = s.streaming;
    let Some(draft) = app.slot().draft.clone() else {
        return div().into_any_element();
    };
    let draft_empty = draft.read(cx).text().trim().is_empty();
    let image_only = !s.pending_images.is_empty() && draft_empty;

    let send_state = state.clone();
    let paste_state = state.clone();
    let owned_draft = draft.clone();
    let mut input = PromptInput::new("composer", &draft, move |_, cx| {
        // Enter while the mic is live ends the dictation instead of
        // sending: recording is the modal activity, and the transcript
        // joins the draft first — a second Enter then sends it.
        if matches!(voice::status(), voice::VoiceStatus::Recording { .. }) {
            send_state.update(cx, |s, cx| s.stop_and_transcribe(cx));
            return;
        }
        let text = owned_draft.read(cx).text().to_string();
        // A message may be image-only: the field may be empty while images
        // are staged.
        if !text.trim().is_empty() || !send_state.read(cx).pending_images.is_empty() {
            owned_draft.update(cx, |input, cx| input.set_text("", cx));
            send_state.update(cx, |s, cx| s.send_text(text, cx));
        }
    });
    // With an empty field mid-run, the in-field send becomes the stop
    // button (aborting just the turn; whatever was queued stays queued).
    // The moment the user types, busy turns off: the send button lights up
    // and Enter steers again. Staged images keep the explicit send in the
    // tool row working while the stop shows.
    if streaming && draft_empty {
        let stop_state = state.clone();
        input = input.busy(move |_, cx| stop_state.update(cx, |s, cx| s.abort_turn(cx)));
    }

    // `/` offers pi's extension commands, prompt templates and skills. The
    // component strips the typed `/query` and hands us the value; commands
    // run by sending `/name`, so the text goes back at the message start.
    let command_choices: Vec<Choice> = s
        .commands
        .iter()
        .map(|command| {
            let slash = format!("/{}", command.name);
            // The picker's popup sizes to its widest row, so a full
            // description would stretch it across the window; keep the hint
            // to one short clause.
            let label = match command.description.as_deref() {
                Some(note) if !note.is_empty() => {
                    let hint: String = note.chars().take(40).collect();
                    let ellipsis = if note.chars().count() > 40 { "…" } else { "" };
                    format!("{slash} — {hint}{ellipsis}")
                }
                _ => slash.clone(),
            };
            Choice::new(slash, label)
        })
        .collect();
    let command_draft = draft.clone();
    let input = input.commands(command_choices, move |command, _, cx| {
        let command = command.to_string();
        command_draft.update(cx, |field, cx| {
            let rest = field.text().trim_start().to_string();
            field.set_text(format!("{command} {rest}"), cx);
        });
    });

    // `@` inserts a project-relative path. Pi expands `@path` only as CLI
    // arguments, never inside a prompt, so the path goes in as plain text and
    // the agent reads it with its own tools.
    let file_choices: Vec<Choice> = s
        .workspace_files
        .iter()
        .map(|path| Choice::new(path.as_str(), path.as_str()))
        .collect();
    let mention_draft = draft.clone();
    let input = input.context(file_choices, move |path, _, cx| {
        let path = format!("{path} ");
        mention_draft.update(cx, |field, cx| field.insert(&path, cx));
    });

    // Staged images above the field, each removable.
    let chips = s.pending_images.iter().map(|image| {
        let attachment = Attachment {
            key: image.key.clone().into(),
            name: image.name.clone().into(),
            bytes: image.data.len() as u64,
            preview: Some(image.preview.to_string_lossy().into_owned().into()),
            progress: None,
        };
        let remove_state = state.clone();
        let key = image.key.clone();
        let chip_id = format!("composer-image-{key}");
        AttachmentChip::new(chip_id, attachment).on_remove(move |_, cx| {
            remove_state.update(cx, |s, cx| {
                s.remove_image(&key);
                cx.notify();
            });
        })
    });
    let chip_row = div().flex().flex_wrap().gap_2().children(chips);

    // Paperclip opens the file dialog; dropped image files join the same
    // staging area.
    let pick_state = state.clone();
    let drop_state = state.clone();
    let queued = {
        let mut rows: Vec<AnyElement> = Vec::new();
        for (ix, text) in s.queued_steers.iter().enumerate() {
            rows.push(queued_chip(
                cx,
                ("queued-steer", ix),
                "queued_steer",
                text.clone(),
                state,
                crate::state::QueueChoice::Steer,
            ));
        }
        for (ix, text) in s.queued_follow_ups.iter().enumerate() {
            rows.push(queued_chip(
                cx,
                ("queued-follow", ix),
                "queued_follow_up",
                text.clone(),
                state,
                crate::state::QueueChoice::FollowUp,
            ));
        }
        div().flex().flex_col().gap_1().children(rows)
    };
    let has_queued = !s.queued_steers.is_empty() || !s.queued_follow_ups.is_empty();
    let queued_row = {
        let clear_state = state.clone();
        div()
            .flex()
            .items_end()
            .gap_2()
            .child(div().flex_1().min_w_0().child(queued))
            .child(
                ely_gpui_component::buttons::Button::new("clear-queue", i18n::t(cx, "clear_queue"))
                    .variant(ButtonVariant::Ghost)
                    .on_click(move |_, _, cx| {
                        clear_state.update(cx, |s, cx| s.clear_queue(cx));
                    }),
            )
    };

    // The queue banner only exists while something is queued: an empty row
    // would still cost the card's vertical gap.
    let mut input = input;
    if has_queued {
        input = input.above(queued_row);
    }
    let input = input
        .above(chip_row)
        .tool(AttachmentButton::new(
            "composer-attach",
            move |paths, _, cx| {
                crate::state::stage_image_files(&pick_state, &paths, cx);
            },
        ))
        .on_drop(move |paths, _, cx| {
            crate::state::stage_image_files(&drop_state, &paths, cx);
        });

    // The model pill sits at the right of the tool row, beside send; a
    // separate stop button appears while the agent runs, next to the
    // steer/follow-up pick that governs mid-run sends.
    let pill = model_pill(s, state.clone(), cx);
    let mic = voice_mic(s, state.clone(), app.voice_focus.clone(), cx);
    let queue_pick = if streaming {
        let steer_state = state.clone();
        let follow_state = state.clone();
        let (steer_label, follow_label) = (
            i18n::t(cx, "queued_steer").to_string(),
            i18n::t(cx, "queued_follow_up").to_string(),
        );
        let current = s.queue_mode;
        let menu = ely_gpui_component::menus::Menu::new()
            .item(
                ely_gpui_component::menus::MenuItem::radio(
                    steer_label,
                    current == QueueChoice::Steer,
                )
                .on_click(move |_, cx| {
                    steer_state.update(cx, |s, cx| s.set_queue_mode(QueueChoice::Steer, cx));
                }),
            )
            .item(
                ely_gpui_component::menus::MenuItem::radio(
                    follow_label,
                    current == QueueChoice::FollowUp,
                )
                .on_click(move |_, cx| {
                    follow_state.update(cx, |s, cx| s.set_queue_mode(QueueChoice::FollowUp, cx));
                }),
            );
        let label = match current {
            QueueChoice::Steer => i18n::t(cx, "queued_steer"),
            QueueChoice::FollowUp => i18n::t(cx, "queued_follow_up"),
        };
        // Delivery granularity for each queue pi holds: all at once, or one
        // message per turn. Steering and follow-ups have independent modes.
        let menu = menu
            .item(ely_gpui_component::menus::MenuItem::submenu(
                i18n::t(cx, "delivery_steer"),
                delivery_menu(s.steer_mode, true, state.clone(), cx),
            ))
            .item(ely_gpui_component::menus::MenuItem::submenu(
                i18n::t(cx, "delivery_follow_up"),
                delivery_menu(s.follow_up_mode, false, state.clone(), cx),
            ));
        Some(
            ely_gpui_component::menus::DropdownMenu::new("composer-queue", label, menu)
                .variant(ButtonVariant::Ghost),
        )
    } else {
        None
    };
    // PromptInput disables its own send button without text; give an
    // image-only message an explicit send affordance too.
    let image_send = image_only.then(|| {
        let send_state = state.clone();
        IconButton::new("composer-send-image", IconName::ArrowUp)
            .variant(ButtonVariant::Primary)
            .tooltip(i18n::t(cx, "send"))
            .on_click(move |_, _, cx| send_state.update(cx, |s, cx| s.send_text(String::new(), cx)))
    });
    let stats_line = stats_caption(s, cx);

    div()
        .id("composer-wrap")
        .flex()
        .flex_col()
        .gap_2()
        // Capture Ctrl+V before the text field: when the clipboard holds an
        // image it becomes an attachment; text pastes fall through to the
        // field's own handler.
        .capture_action(move |_: &Paste, _window, cx| {
            let Some(item) = cx.read_from_clipboard() else {
                return;
            };
            for entry in item.entries() {
                if let ClipboardEntry::Image(image) = entry {
                    let (mime, _) = mime_of_format(image.format);
                    let bytes = image.bytes.clone();
                    let mime = mime.to_string();
                    paste_state.update(cx, |s, cx| {
                        if s.stage_image(None, bytes, cx) {
                            if let Some(last) = s.pending_images.last_mut() {
                                last.mime = mime;
                            }
                            cx.notify();
                        }
                    });
                    cx.stop_propagation();
                    return;
                }
            }
        })
        .child({
            let mut input = input.tool(
                // A growable spacer with the controls pinned to its right edge:
                // the component's own spacer then gets no space to expand.
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .child(mic)
                    .children(queue_pick)
                    .children(image_send)
                    .child(pill),
            );
            // The waveform/progress line hugs the field from above, like
            // the queued-messages row does.
            let draft_focus = app
                .slot()
                .draft
                .as_ref()
                .map(|draft| draft.read(cx).focus().clone());
            if let Some(row) = voice_row(s, state.clone(), app.voice_focus.clone(), draft_focus, cx)
            {
                input = input.above(row);
            }
            input
        })
        .when_some(stats_line, |this, line| {
            this.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_size(px(11.))
                    .text_color(colors.fg_subtle)
                    .children(context_gauge(s, cx))
                    .child(line),
            )
        })
        .into_any_element()
}

/// The composer's mic button: starts and stops dictation, or offers the
/// model download while it is missing. Busy states (downloading,
/// transcribing) and a failed download read as disabled — the settings
/// page owns the retry. A successful start moves focus onto the recording
/// row, where the scoped Enter/Space bindings live.
fn voice_mic(
    s: &AppState,
    state: Entity<AppState>,
    voice_focus: FocusHandle,
    cx: &App,
) -> IconButton {
    let (recording, enabled, tooltip) = match s.voice_status() {
        voice::VoiceStatus::Recording { .. } => (true, true, i18n::t(cx, "voice_stop")),
        voice::VoiceStatus::Idle => (false, true, i18n::t(cx, "voice_record")),
        voice::VoiceStatus::NoModel => (false, true, i18n::t(cx, "voice_model_missing")),
        voice::VoiceStatus::Downloading { received, total } => {
            let percent = voice::download_percent(received, total);
            let label = i18n::t_arg(cx, "voice_model_downloading", "p", &percent.to_string());
            (false, false, label)
        }
        voice::VoiceStatus::Transcribing => (false, false, i18n::t(cx, "voice_transcribing")),
        voice::VoiceStatus::ModelFailed { .. } => (false, false, i18n::t(cx, "voice_model_failed")),
    };
    let click_state = state;
    IconButton::new(
        "composer-voice",
        if recording {
            IconName::Square
        } else {
            IconName::Mic
        },
    )
    .variant(if recording {
        ButtonVariant::Secondary
    } else {
        ButtonVariant::Ghost
    })
    .tooltip(tooltip)
    .disabled(!enabled)
    .on_click(move |_, window, cx| {
        click_state.update(cx, |s, cx| s.voice_mic_clicked(cx));
        if matches!(voice::status(), voice::VoiceStatus::Recording { .. }) {
            window.focus(&voice_focus, cx);
        }
    })
}

/// The line above the field while voice work runs: the live waveform with
/// a cancel button while recording, or a quiet progress/transcribing note.
/// The recording row owns the keyboard while it exists — `key_context`
/// arms the scoped Enter/Space bindings, and cancelling hands focus back
/// to the field.
fn voice_row(
    s: &AppState,
    state: Entity<AppState>,
    voice_focus: FocusHandle,
    draft_focus: Option<FocusHandle>,
    cx: &App,
) -> Option<AnyElement> {
    match s.voice_status() {
        voice::VoiceStatus::Recording { since } => {
            let cancel_state = state;
            Some(
                div()
                    .id("composer-voice-live")
                    .key_context("VoiceRecording")
                    .track_focus(&voice_focus)
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(VoiceWaveform::new(
                        "composer-voice-wave",
                        since,
                        crate::voice::bars(),
                    ))
                    .child(
                        IconButton::new("composer-voice-cancel", IconName::X)
                            .variant(ButtonVariant::Ghost)
                            .tooltip(i18n::t(cx, "voice_cancel"))
                            .on_click(move |_, window, cx| {
                                cancel_state.update(cx, |s, cx| s.voice_cancel(cx));
                                if let Some(draft) = &draft_focus {
                                    window.focus(draft, cx);
                                }
                            }),
                    )
                    .into_any_element(),
            )
        }
        voice::VoiceStatus::Transcribing => Some(voice_note(cx, i18n::t(cx, "voice_transcribing"))),
        voice::VoiceStatus::Downloading { received, total } => {
            let percent = voice::download_percent(received, total);
            Some(voice_note(
                cx,
                i18n::t_arg(cx, "voice_model_downloading", "p", &percent.to_string()),
            ))
        }
        _ => None,
    }
}

/// A centered, quiet one-line status, styled like the stats caption.
fn voice_note(cx: &App, label: SharedString) -> AnyElement {
    div()
        .flex()
        .justify_center()
        .text_size(px(11.))
        .text_color(cx.theme().colors.fg_subtle)
        .child(label)
        .into_any_element()
}

/// A slim context-occupancy gauge beside the stats line. pi computes
/// tokens vs the model's window at every settle; the fill turns amber
/// then red as the window fills, so the compaction moment is visible
/// before it happens.
fn context_gauge(s: &AppState, cx: &App) -> Option<AnyElement> {
    let stats = s.stats.as_ref()?;
    let ctx = stats.context_usage.as_ref()?;
    let percent = ctx
        .percent
        .or_else(|| match (ctx.tokens, ctx.context_window) {
            (Some(tokens), Some(window)) if window > 0 => {
                Some(tokens as f64 / window as f64 * 100.0)
            }
            _ => None,
        })?
        .clamp(0.0, 100.0);
    let colors = &cx.theme().colors;
    let fill = if percent > 90.0 {
        colors.danger
    } else if percent > 70.0 {
        colors.warning
    } else {
        colors.success
    };
    Some(
        div()
            .flex_none()
            .w(px(72.))
            .h(px(4.))
            .rounded_full()
            .bg(colors.border)
            .overflow_hidden()
            .child(
                div()
                    .h_full()
                    .w(relative(percent as f32 / 100.0))
                    .rounded_full()
                    .bg(fill),
            )
            .into_any_element(),
    )
}

/// Delivery granularity for one queue: all messages at once or one per turn.
fn delivery_menu(
    current: Option<pi_rpc::protocol::QueueMode>,
    steering: bool,
    state: Entity<AppState>,
    cx: &App,
) -> Menu {
    use pi_rpc::protocol::QueueMode;
    let (all_label, one_label) = (
        i18n::t(cx, "deliver_all").to_string(),
        i18n::t(cx, "deliver_one").to_string(),
    );
    let all_state = state.clone();
    let one_state = state;
    Menu::new()
        .item(
            MenuItem::radio(all_label, current != Some(QueueMode::OneAtATime)).on_click(
                move |_, cx| {
                    all_state.update(cx, |s, cx| {
                        s.set_queue_delivery(steering, QueueMode::All, cx)
                    });
                },
            ),
        )
        .item(
            MenuItem::radio(one_label, current == Some(QueueMode::OneAtATime)).on_click(
                move |_, cx| {
                    one_state.update(cx, |s, cx| {
                        s.set_queue_delivery(steering, QueueMode::OneAtATime, cx)
                    });
                },
            ),
        )
}

/// One pill reading `Model Level`, opening a two-row menu: the model list and
/// the thinking levels, each as a submenu with the active value on the right.
fn model_pill(s: &AppState, picker: Entity<AppState>, cx: &App) -> DropdownMenu {
    let model_name = s
        .current_model
        .as_ref()
        .map(|m| m.name.clone())
        .unwrap_or_else(|| i18n::t(cx, "model").to_string());
    let level = s
        .thinking_level
        .map(|level| level_slug(level).to_string())
        .unwrap_or_default();
    let label = if level.is_empty() {
        model_name.clone()
    } else {
        format!("{model_name} {level}")
    };

    // 模型 ▸ every configured model, the active one checked. Identity is
    // (provider, id): two providers may expose the same model id.
    let current = s
        .current_model
        .as_ref()
        .map(|m| (m.provider.clone().unwrap_or_default(), m.id.clone()));
    let mut models = Menu::new();
    for model in &s.models {
        let picker = picker.clone();
        let id = model.id.clone();
        let provider = model.provider.clone().unwrap_or_default();
        let checked = current
            .as_ref()
            .is_some_and(|(current_provider, current_id)| {
                current_provider == &provider && current_id == &id
            });
        models = models.item(MenuItem::radio(model.name.clone(), checked).on_click(
            move |_, cx| {
                let id = id.clone();
                let provider = provider.clone();
                picker.update(cx, |s, cx| s.set_model(&provider, &id, cx));
            },
        ));
    }

    // 推理等级 ▸ the levels the current model supports.
    let mut levels = Menu::new();
    for &level in &s.thinking_levels {
        let picker = picker.clone();
        let checked = s.thinking_level == Some(level);
        levels = levels.item(
            MenuItem::radio(level_slug(level), checked).on_click(move |_, cx| {
                picker.update(cx, |s, cx| s.set_thinking(level, cx));
            }),
        );
    }

    let menu = Menu::new()
        .item(MenuItem::submenu(i18n::t(cx, "model"), models).keys(model_name))
        .item(
            MenuItem::submenu(i18n::t(cx, "thinking"), levels)
                .keys(level_default(s, i18n::t(cx, "thinking"))),
        );

    DropdownMenu::new("composer-model", label, menu)
}

/// The row's trailing value, falling back to a dash when unset.
fn level_default(s: &AppState, fallback: SharedString) -> SharedString {
    match s.thinking_level {
        Some(level) => SharedString::from(level_slug(level)),
        None => fallback,
    }
}

/// `12 条消息 · 3.4M tok · 缓存命中 99% · 上下文 61% · 成本 $0.0123`,
/// or nothing before a run.
fn stats_caption(s: &AppState, cx: &App) -> Option<SharedString> {
    let stats = s.stats.as_ref()?;
    let mut parts: Vec<String> = Vec::new();
    if stats.total_messages > 0 {
        parts.push(
            i18n::t_arg(
                cx,
                "status_messages",
                "n",
                &stats.total_messages.to_string(),
            )
            .to_string(),
        );
    }
    if let Some(tokens) = stats.tokens.as_ref() {
        let total = tokens.total_tokens.unwrap_or(tokens.input + tokens.output);
        if total > 0 {
            parts.push(format!(
                "{} {}",
                compact_count(total),
                i18n::t(cx, "tok_short")
            ));
            if let Some(hit) = cache_hit_percent(tokens.input, tokens.cache_read) {
                parts.push(i18n::t_arg(cx, "status_cache", "p", &hit).to_string());
            }
        }
    }
    if let Some(ctx) = stats.context_usage.as_ref()
        && let Some(percent) = ctx.percent
    {
        parts.push(i18n::t_arg(cx, "status_ctx", "p", &format!("{percent:.0}")).to_string());
    }
    let cost = stats.cost.or_else(|| {
        stats
            .tokens
            .as_ref()
            .and_then(|tokens| tokens.cost.as_ref().and_then(|cost| cost.total))
    });
    if let Some(cost) = cost
        && cost > 0.0
    {
        parts.push(i18n::t_arg(cx, "status_cost", "c", &format_cost(cost)).to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · ").into())
    }
}

fn format_cost(cost: f64) -> String {
    if cost >= 1.0 {
        format!("${cost:.2}")
    } else if cost >= 0.01 {
        format!("${cost:.3}")
    } else {
        format!("${cost:.4}")
    }
}

/// `12_345_678` → `12.3M`, `45_678` → `45.7k`.
fn compact_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Cache hit percent, rounded; None when nothing to divide.
fn cache_hit_percent(input: u64, cache_read: u64) -> Option<String> {
    (cache_read * 100)
        .checked_div(input + cache_read)
        .map(|p| p.to_string())
}

/// One message waiting in pi's queue, labelled by which queue it is in.
/// Clicking recalls it into the composer for editing: pi has no
/// remove-one command, so the whole queue cycles (see
/// `AppState::recall_queued`).
fn queued_chip(
    cx: &App,
    id: (&'static str, usize),
    label_key: &'static str,
    text: gpui::SharedString,
    state: &gpui::Entity<AppState>,
    side: crate::state::QueueChoice,
) -> AnyElement {
    let theme = cx.theme();
    let colors = &theme.colors;
    let ix = id.1;
    let click_state = state.clone();
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_1()
        .rounded(theme.radius(ely_gpui_component::theme::Radius::Sm))
        .bg(colors.info_subtle)
        .text_size(theme.text_size(ely_gpui_component::theme::TextSize::Xs))
        .child(
            div()
                .flex_none()
                .text_color(colors.info)
                .child(i18n::t(cx, label_key)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(colors.fg_muted)
                .child(text),
        )
        .id(id)
        .cursor_pointer()
        .hover(|style| style.text_color(colors.fg))
        .on_click(move |_, _, cx| {
            click_state.update(cx, |s, cx| s.recall_queued(side, ix, cx));
        })
        .into_any_element()
}

/// gpui's clipboard image format, as the mime string pi expects.
fn mime_of_format(format: gpui::ImageFormat) -> (&'static str, &'static str) {
    match format {
        gpui::ImageFormat::Png => ("image/png", "png"),
        gpui::ImageFormat::Jpeg => ("image/jpeg", "jpg"),
        gpui::ImageFormat::Webp => ("image/webp", "webp"),
        gpui::ImageFormat::Gif => ("image/gif", "gif"),
        gpui::ImageFormat::Svg => ("image/svg+xml", "svg"),
        gpui::ImageFormat::Bmp => ("image/bmp", "bmp"),
        // pi accepts png/jpeg/webp/gif/bmp; the rest are refused at staging.
        _ => ("application/octet-stream", "bin"),
    }
}
