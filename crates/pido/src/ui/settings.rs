//! The settings window: a modal card over the main window with a nav
//! column (general / models / skills / extensions) and a content pane.
//!
//! The General page edits pido's own preferences and the active session's
//! pi-side toggles. The other three pages edit pi's configuration files
//! directly (pi has no RPC for them): pi startup defaults, skill toggles,
//! extension entries, and provider sign-in/-out. pi reads those files at
//! startup, so edits name themselves on the page with a restart hint.
//! Everything shown was snapshotted once when the window opened
//! ([`SettingsSnapshot`]); writes patch the snapshot in place.

use std::path::{Path, PathBuf};

use ely_gpui_component::buttons::{Button, ButtonVariant, IconButton};
use ely_gpui_component::forms::{Input, Switch, TextInput};
use ely_gpui_component::menus::DropdownMenu;
use ely_gpui_component::primitives::{Icon, IconName};
use ely_gpui_component::theme::{ActiveTheme, ControlSize, IconSize};
use gpui::{
    AnyElement, App, Div, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div,
    prelude::FluentBuilder, px, relative, rgba,
};
use pi_rpc::config;
use pi_rpc::resources::{
    BUILTIN_EXTENSIONS, ExtensionChannel, ExtensionEntry, Scope, SkillSummary,
};

use crate::i18n;
use crate::settings::{Settings, ThemePref, apply_theme_pref, save_setting};
use crate::state::{Conn, level_slug};
use crate::ui::app::{ModelsPicker, PidoApp};

/// Which settings page the window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    General,
    Models,
    Skills,
    Extensions,
}

const ALL_PAGES: [SettingsPage; 4] = [
    SettingsPage::General,
    SettingsPage::Models,
    SettingsPage::Skills,
    SettingsPage::Extensions,
];

impl SettingsPage {
    fn icon(self) -> IconName {
        match self {
            SettingsPage::General => IconName::Settings,
            SettingsPage::Models => IconName::Cpu,
            SettingsPage::Skills => IconName::Sparkles,
            SettingsPage::Extensions => IconName::Puzzle,
        }
    }

    fn title(self, cx: &App) -> SharedString {
        let key = match self {
            SettingsPage::General => "settings_general",
            SettingsPage::Models => "settings_models",
            SettingsPage::Skills => "settings_skills",
            SettingsPage::Extensions => "settings_extensions",
        };
        i18n::t(cx, key)
    }

    fn detail(self, cx: &App) -> SharedString {
        let key = match self {
            SettingsPage::General => "settings_general_detail",
            SettingsPage::Models => "settings_models_detail",
            SettingsPage::Skills => "settings_skills_detail",
            SettingsPage::Extensions => "settings_extensions_detail",
        };
        i18n::t(cx, key)
    }
}

/// One scanned pi installation on this machine, for the settings picker.
#[derive(Debug, Clone)]
pub struct PiInstallInfo {
    /// Absolute path of the executable (a `.cmd`/`.bat` shim on Windows).
    pub path: String,
    /// `pi --version` output, when the probe answered.
    pub version: Option<String>,
}

impl PiInstallInfo {
    /// The segment's label: the version when known, else the install
    /// directory's name.
    pub fn label(&self) -> String {
        match &self.version {
            Some(version) => format!("pi {version}"),
            None => std::path::Path::new(&self.path)
                .parent()
                .and_then(|dir| dir.file_name())
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.path.clone()),
        }
    }
}

/// Everything the window shows, read once per open. Files are tiny, so a
/// synchronous read on the click path is fine — and keeps the render path
/// free of file IO.
#[derive(Clone)]
pub struct SettingsSnapshot {
    pub theme_pref: ThemePref,
    pub locale: String,
    pub queue_mode: String,
    /// `"bundled"` or the picked installation's path, as stored.
    pub pi_source: String,
    pub update_check: bool,
    pub agent_dir: Option<PathBuf>,
    /// The active session's project directory, when one is open; project
    /// scope writes land in its `.pi/settings.json`.
    pub project_cwd: Option<PathBuf>,
    /// pi's global settings.json, raw.
    pub pi_settings: serde_json::Value,
    /// The project's `.pi/settings.json`, raw; `Null` when absent.
    pub project_settings: serde_json::Value,
    /// Providers with stored credentials, as (provider, credential type) —
    /// `oauth` or `api_key`, read from auth.json.
    pub auth_credentials: Vec<(String, String)>,
    /// Providers whose `pi auth check` passed at probe time; env-var-backed
    /// ones are here too, without an auth.json entry.
    pub ready_providers: Vec<String>,
    pub skills: Vec<SkillSummary>,
    pub extensions: Vec<ExtensionEntry>,
}

impl SettingsSnapshot {
    pub fn load(project_cwd: Option<&Path>, ready_providers: Vec<String>) -> Self {
        let persisted = Settings::load();
        let agent_dir = pi_rpc::client::pi_agent_dir();
        let project_settings = project_cwd
            .map(config::project_settings_path)
            .and_then(|path| config::read_json(&path).ok())
            .unwrap_or(serde_json::Value::Null);
        Self {
            theme_pref: persisted.theme_pref(),
            locale: persisted.locale.unwrap_or_else(|| i18n::ZH.to_string()),
            queue_mode: persisted.queue_mode.unwrap_or_else(|| "steer".to_string()),
            pi_source: persisted
                .pi_source
                .clone()
                .unwrap_or_else(|| "bundled".to_string()),
            update_check: persisted.update_check.unwrap_or(true),
            project_cwd: project_cwd.map(Path::to_path_buf),
            pi_settings: pi_rpc::client::pi_agent_settings(),
            project_settings,
            auth_credentials: agent_dir
                .as_deref()
                .map(config::auth_credentials)
                .unwrap_or_default(),
            ready_providers,
            skills: pi_rpc::resources::pi_skills(agent_dir.as_deref(), project_cwd),
            extensions: pi_rpc::resources::pi_extensions(agent_dir.as_deref(), project_cwd),
            agent_dir,
        }
    }

    /// Re-read both settings files into the snapshot after a write, so the
    /// next frame shows exactly what pi will read at its next startup.
    pub(crate) fn refresh_settings_files(&mut self) {
        self.pi_settings = pi_rpc::client::pi_agent_settings();
        self.project_settings = self
            .project_cwd
            .as_deref()
            .map(config::project_settings_path)
            .and_then(|path| config::read_json(&path).ok())
            .unwrap_or(serde_json::Value::Null);
    }

    /// Re-read auth.json after a sign-out or a stored key.
    pub(crate) fn refresh_auth_files(&mut self) {
        if let Some(agent_dir) = self.agent_dir.as_deref() {
            self.auth_credentials = config::auth_credentials(agent_dir);
        }
    }

    /// pi's stored thinking level for one model
    /// (`modelThinkingLevels["provider/model"]`), when set.
    pub(crate) fn model_thinking(&self, provider: &str, model: &str) -> Option<String> {
        self.pi_settings
            .get("modelThinkingLevels")?
            .get(format!("{provider}/{model}"))?
            .as_str()
            .map(String::from)
    }

    pub(crate) fn setting_str(&self, key: &str) -> Option<String> {
        self.pi_settings
            .get(key)
            .and_then(|value| value.as_str())
            .map(String::from)
    }
}

/// The whole settings window, riding at the root above every pane.
/// `None` while it is closed.
pub fn settings_overlay(
    shell: &PidoApp,
    view: &Entity<PidoApp>,
    _window: &mut Window,
    cx: &App,
) -> Option<AnyElement> {
    let page = shell.settings_open?;
    let snapshot = shell.settings_snapshot.as_ref()?;
    let colors = &cx.theme().colors;

    let scrim = div()
        .id("settings-overlay")
        // The overlay owns the keyboard while it is up: without this the
        // composer behind it keeps the focus and typing reaches the chat.
        .track_focus(&shell.settings_focus)
        .absolute()
        .inset_0()
        .occlude()
        .bg(rgba(0x00000059))
        .on_mouse_down(gpui::MouseButton::Left, {
            let view = view.downgrade();
            move |_, _, cx| {
                view.update(cx, |this, cx| this.close_settings(cx)).ok();
            }
        })
        .child(
            // Clicks inside the card must not fall through to the scrim's
            // close handler.
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("settings-card")
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(relative(0.82))
                        .max_w(px(1000.))
                        .min_w(px(760.))
                        .h(relative(0.75))
                        .max_h(px(680.))
                        .min_h(px(460.))
                        .flex()
                        .flex_col()
                        .rounded_lg()
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.surface)
                        .shadow_lg()
                        .overflow_hidden()
                        .child(header(view, snapshot, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .child(nav_column(page, view, cx))
                                .child(content_pane(shell, page, snapshot, view, cx)),
                        ),
                ),
        );
    Some(scrim.into_any_element())
}

/// Title, reveal-config button, close button.
fn header(view: &Entity<PidoApp>, snapshot: &SettingsSnapshot, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    let open_target = config_file_target(snapshot);
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .px_4()
        .h(px(52.))
        .border_b_1()
        .border_color(colors.border)
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.fg)
                .child(i18n::t(cx, "settings").to_string()),
        )
        .child(div().flex_1())
        .child(
            Button::new("settings-open-config", i18n::t(cx, "open_config_file"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _, _| crate::state::reveal_in_folder(&open_target)),
        )
        .child(
            IconButton::new("settings-close", IconName::X)
                .variant(ButtonVariant::Ghost)
                .tooltip(i18n::t(cx, "close"))
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |this, cx| this.close_settings(cx));
                    }
                }),
        )
}

/// The file `打开配置文件` should reveal: pi's settings.json when it
/// exists, otherwise the agent directory itself.
fn config_file_target(snapshot: &SettingsSnapshot) -> PathBuf {
    let dir = snapshot
        .agent_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    let settings = dir.join("settings.json");
    if settings.is_file() { settings } else { dir }
}

/// The nav column: one row per page, the active one highlighted.
fn nav_column(active: SettingsPage, view: &Entity<PidoApp>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex_none()
        .w(px(190.))
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .border_r_1()
        .border_color(colors.border)
        .children(ALL_PAGES.map(|page| {
            let selected = page == active;
            div()
                .id(gpui::ElementId::Name(match page {
                    SettingsPage::General => "nav-general".into(),
                    SettingsPage::Models => "nav-models".into(),
                    SettingsPage::Skills => "nav-skills".into(),
                    SettingsPage::Extensions => "nav-extensions".into(),
                }))
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(colors.selection).text_color(colors.fg)
                })
                .when(!selected, |row| {
                    row.text_color(colors.fg_muted)
                        .hover(|row| row.bg(colors.hover))
                })
                .child(
                    Icon::new(page.icon())
                        .size(IconSize::Sm)
                        .color(if selected {
                            colors.info
                        } else {
                            colors.fg_subtle
                        }),
                )
                .child(div().text_sm().child(page.title(cx).to_string()))
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |this, cx| this.set_settings_page(page, cx));
                    }
                })
        }))
}

/// The right pane: page title and description over the page's sections.
fn content_pane(
    shell: &PidoApp,
    page: SettingsPage,
    snapshot: &SettingsSnapshot,
    view: &Entity<PidoApp>,
    cx: &App,
) -> gpui::Stateful<Div> {
    let colors = &cx.theme().colors;
    let body = match page {
        SettingsPage::General => general_page(shell, snapshot, view, cx).into_any_element(),
        SettingsPage::Models => models_page(shell, snapshot, view, cx).into_any_element(),
        SettingsPage::Skills => skills_page(snapshot, view, cx).into_any_element(),
        SettingsPage::Extensions => extensions_page(shell, snapshot, view, cx).into_any_element(),
    };
    div()
        .id("settings-content")
        .flex_1()
        .min_w_0()
        .overflow_y_scroll()
        .px_6()
        .py_5()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.fg)
                        .child(page.title(cx).to_string()),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.fg_muted)
                        .child(page.detail(cx).to_string()),
                ),
        )
        .child(body)
}

/// A titled block of rows.
fn section(title: impl Into<SharedString>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div().flex().flex_col().gap_2().child(
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.fg)
            .child(title.into().to_string()),
    )
}

/// One settings row: a title, optional description, and a control at the
/// trailing edge.
fn row(title: impl Into<SharedString>, detail: Option<SharedString>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .flex_1()
                .child(
                    div()
                        .text_sm()
                        .text_color(colors.fg)
                        .child(title.into().to_string()),
                )
                .children(detail.map(|detail| {
                    div()
                        .text_xs()
                        .text_color(colors.fg_subtle)
                        .child(detail.to_string())
                })),
        )
}

/// A small hand-rolled segment button, the low-risk stand-in for a
/// segmented control: selected rows get the info accent.
fn seg(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
    view: &Entity<PidoApp>,
    cx: &App,
    on_click: impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static,
) -> gpui::Stateful<Div> {
    let colors = &cx.theme().colors;
    div()
        .id(id.into())
        .px_3()
        .py_1()
        .rounded_md()
        .text_sm()
        .cursor_pointer()
        .when(selected, |seg| {
            seg.bg(colors.info)
                .text_color(colors.surface)
                .font_weight(FontWeight::MEDIUM)
        })
        .when(!selected, |seg| {
            seg.text_color(colors.fg_muted)
                .hover(|seg| seg.bg(colors.hover))
        })
        .child(label.into().to_string())
        .on_click({
            let view = view.clone();
            move |_, _, cx| {
                view.update(cx, |shell, cx| on_click(shell, cx));
            }
        })
}

// ---------------------------------------------------------------------------
// 通用设置
// ---------------------------------------------------------------------------

fn general_page(
    shell: &PidoApp,
    snapshot: &SettingsSnapshot,
    view: &Entity<PidoApp>,
    cx: &App,
) -> Div {
    let connected = live_connection(shell, cx);
    div()
        .flex()
        .flex_col()
        .gap_4()
        // 外观
        .child({
            let mut block = section(i18n::t(cx, "settings_appearance"), cx);
            block = block.child(
                row(i18n::t(cx, "settings_appearance_detail"), None, cx)
                    .child(seg_group_children(snapshot, view, cx)),
            );
            block
        })
        // 语言
        .child(
            section(i18n::t(cx, "language"), cx).child(
                row(i18n::t(cx, "settings_language_detail"), None, cx).child(
                    div()
                        .flex()
                        .flex_none()
                        .gap_1()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors.border)
                        .p_1()
                        .child(seg(
                            "lang-zh",
                            "中文",
                            snapshot.locale == i18n::ZH,
                            view,
                            cx,
                            locale_click(i18n::ZH.to_string()),
                        ))
                        .child(seg(
                            "lang-en",
                            "English",
                            snapshot.locale == i18n::EN,
                            view,
                            cx,
                            locale_click(i18n::EN.to_string()),
                        )),
                ),
            ),
        )
        // pi 行为
        .child({
            let mut block = section(i18n::t(cx, "settings_pi_behavior"), cx);
            if !connected {
                block = block.child(hint(i18n::t(cx, "settings_need_session"), cx));
            }
            let s = shell.slot().state.read(cx);
            let auto_compact = s.auto_compaction.unwrap_or(true);
            let auto_retry = s.auto_retry.unwrap_or(true);
            block
                .child(
                    row(
                        i18n::t(cx, "settings_pi_source"),
                        Some(i18n::t(cx, "settings_pi_source_detail")),
                        cx,
                    )
                    .child(pi_source_segs(shell, view, cx)),
                )
                .child(
                    row(
                        i18n::t(cx, "auto_compact"),
                        Some(i18n::t(cx, "auto_compact_detail")),
                        cx,
                    )
                    .child(switch_row(
                        "switch-auto-compact",
                        auto_compact,
                        connected,
                        view,
                    )),
                )
                .child(
                    row(
                        i18n::t(cx, "compact_now"),
                        Some(i18n::t(cx, "compact_now_detail")),
                        cx,
                    )
                    .child(
                        Button::new("settings-compact-now", i18n::t(cx, "run_now"))
                            .variant(ButtonVariant::Secondary)
                            .disabled(!connected)
                            .on_click({
                                let view = view.clone();
                                move |_, _, cx| {
                                    view.update(cx, |shell, cx| {
                                        shell.slot().state.update(cx, |s, cx| s.compact_now(cx));
                                    });
                                }
                            }),
                    ),
                )
                .child(
                    row(
                        i18n::t(cx, "auto_retry"),
                        Some(i18n::t(cx, "auto_retry_detail")),
                        cx,
                    )
                    .child(switch_row(
                        "switch-auto-retry",
                        auto_retry,
                        connected,
                        view,
                    )),
                )
        })
        // 语音输入:模型下载与状态。转写是本地的,这里只管模型生命周期。
        .child({
            let block = section(i18n::t(cx, "settings_voice"), cx);
            let status = shell.slot().state.read(cx).voice_status();
            let (label, action) = match status {
                crate::voice::VoiceStatus::NoModel => (
                    i18n::t(cx, "voice_no_model"),
                    Some((i18n::t(cx, "voice_download"), false)),
                ),
                crate::voice::VoiceStatus::ModelFailed { .. } => (
                    i18n::t(cx, "voice_model_failed"),
                    Some((i18n::t(cx, "voice_retry"), false)),
                ),
                crate::voice::VoiceStatus::Downloading { received, total } => {
                    let percent = crate::voice::download_percent(received, total);
                    (
                        i18n::t_arg(cx, "voice_model_downloading", "p", &percent.to_string()),
                        Some((i18n::t(cx, "voice_download"), true)),
                    )
                }
                _ => (i18n::t(cx, "voice_model_ready"), None),
            };
            let mut line = row(label, Some(i18n::t(cx, "settings_voice_detail")), cx);
            if let Some((button, disabled)) = action {
                line = line.child(
                    Button::new("settings-voice-download", button)
                        .variant(ButtonVariant::Secondary)
                        .disabled(disabled)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| {
                                    shell.slot().state.update(cx, |s, cx| {
                                        s.start_voice_download(cx);
                                    });
                                });
                            }
                        }),
                );
            }
            block.child(line)
        })
        // 队列与更新
        .child(
            section(i18n::t(cx, "settings_queue_update"), cx)
                .child(
                    row(
                        i18n::t(cx, "settings_queue_default"),
                        Some(i18n::t(cx, "settings_queue_default_detail")),
                        cx,
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .gap_1()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().colors.border)
                            .p_1()
                            .child(seg(
                                "queue-steer",
                                i18n::t(cx, "queued_steer"),
                                snapshot.queue_mode == "steer",
                                view,
                                cx,
                                queue_mode_click("steer".to_string()),
                            ))
                            .child(seg(
                                "queue-followup",
                                i18n::t(cx, "queued_follow_up"),
                                snapshot.queue_mode == "follow_up",
                                view,
                                cx,
                                queue_mode_click("follow_up".to_string()),
                            )),
                    ),
                )
                .child(
                    row(i18n::t(cx, "settings_update_check"), None, cx).child(switch_row(
                        "switch-update-check",
                        snapshot.update_check,
                        true,
                        view,
                    )),
                ),
        )
        // 思考等级
        .child(thinking_section(shell, view, cx))
}

/// The three appearance segments. Kept as a helper because the surrounding
/// row builder already holds a `cx` borrow.
fn seg_group_children(snapshot: &SettingsSnapshot, view: &Entity<PidoApp>, cx: &App) -> Div {
    div()
        .flex()
        .flex_none()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors.border)
        .p_1()
        .child(seg(
            "theme-dark",
            i18n::t(cx, "appearance_dark"),
            snapshot.theme_pref == ThemePref::Dark,
            view,
            cx,
            theme_click(ThemePref::Dark),
        ))
        .child(seg(
            "theme-light",
            i18n::t(cx, "appearance_light"),
            snapshot.theme_pref == ThemePref::Light,
            view,
            cx,
            theme_click(ThemePref::Light),
        ))
        .child(seg(
            "theme-system",
            i18n::t(cx, "appearance_system"),
            snapshot.theme_pref == ThemePref::System,
            view,
            cx,
            theme_click(ThemePref::System),
        ))
}

/// Whether the active slot has a pi that can take runtime toggles.
fn live_connection(shell: &PidoApp, cx: &App) -> bool {
    matches!(
        shell.slot().state.read(cx).conn,
        Conn::Live | Conn::Reconnecting { .. }
    )
}

/// The pi-source segments: the bundled pi plus every installation the
/// background scan found. Kept as a helper because the surrounding row
/// builder already holds a `cx` borrow.
fn pi_source_segs(shell: &PidoApp, view: &Entity<PidoApp>, cx: &App) -> Div {
    let selected = shell
        .settings_snapshot
        .as_ref()
        .map(|snapshot| snapshot.pi_source.as_str())
        .unwrap_or("bundled");
    let mut group = div()
        .flex()
        .flex_none()
        .flex_wrap()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors.border)
        .p_1()
        .child(seg(
            "pi-bundled",
            i18n::t(cx, "pi_source_bundled"),
            selected == "bundled",
            view,
            cx,
            pi_source_click(crate::settings::PiSourcePref::Bundled),
        ));
    for install in &shell.pi_installs {
        let stored = install.path.clone();
        group = group.child(seg(
            stored.clone(),
            install.label(),
            selected == stored.as_str(),
            view,
            cx,
            pi_source_click(crate::settings::PiSourcePref::Path(
                std::path::PathBuf::from(stored),
            )),
        ));
    }
    if shell.pi_scan_running {
        group = group.child(
            div()
                .px_3()
                .py_1()
                .text_sm()
                .text_color(cx.theme().colors.fg_subtle)
                .child(i18n::t(cx, "pi_scan_running").to_string()),
        );
    }
    group
}

fn pi_source_click(
    pref: crate::settings::PiSourcePref,
) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        save_setting(|settings| settings.set_pi_source(&pref));
        // New connections spawn the chosen pi; forget the cached probe so
        // the next slot's banner reflects it. Live sessions are untouched —
        // reconnecting applies the choice.
        crate::state::AppState::clear_shared_environment();
        if let Some(snapshot) = shell.settings_snapshot.as_mut() {
            snapshot.pi_source = pref.to_stored();
        }
        cx.notify();
    }
}

fn theme_click(pref: ThemePref) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        save_setting(|settings| settings.set_theme_pref(pref));
        apply_theme_pref(pref, cx);
        if let Some(snapshot) = shell.settings_snapshot.as_mut() {
            snapshot.theme_pref = pref;
        }
        cx.notify();
    }
}

fn locale_click(locale: String) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        save_setting(|settings| settings.locale = Some(locale.clone()));
        ely_gpui_component::i18n::I18n::set_locale(&locale, cx);
        if let Some(snapshot) = shell.settings_snapshot.as_mut() {
            snapshot.locale = locale.clone();
        }
        cx.notify();
    }
}

fn queue_mode_click(mode: String) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        save_setting(|settings| settings.queue_mode = Some(mode.clone()));
        if let Some(snapshot) = shell.settings_snapshot.as_mut() {
            snapshot.queue_mode = mode.clone();
        }
        cx.notify();
    }
}

fn update_check_click(on: bool) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        save_setting(|settings| settings.update_check = Some(on));
        if let Some(snapshot) = shell.settings_snapshot.as_mut() {
            snapshot.update_check = on;
        }
        cx.notify();
    }
}

/// A Switch wired to either a persisted pido preference or the live
/// session's pi-side toggle. `enabled=false` greys it out.
fn switch_row(id: &'static str, on: bool, enabled: bool, view: &Entity<PidoApp>) -> Switch {
    let mut switch = Switch::new(id, on).disabled(!enabled);
    match id {
        "switch-auto-compact" => {
            let view = view.clone();
            switch = switch.on_change(move |on, _, cx| {
                view.update(cx, |shell, cx| shell.set_auto_compaction(on, cx));
            });
        }
        "switch-auto-retry" => {
            let view = view.clone();
            switch = switch.on_change(move |on, _, cx| {
                view.update(cx, |shell, cx| shell.set_auto_retry(on, cx));
            });
        }
        "switch-update-check" => {
            let view = view.clone();
            switch = switch.on_change(move |on, _, cx| {
                view.update(cx, |shell, cx| update_check_click(on)(shell, cx));
            });
        }
        _ => {}
    }
    switch
}

/// The thinking-level segments, mirroring the composer's level menu: the
/// levels come from the live session, the click goes through
/// `AppState::set_thinking`.
fn thinking_section(shell: &PidoApp, view: &Entity<PidoApp>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    let s = shell.slot().state.read(cx);
    let levels = s.thinking_levels.clone();
    let current = s.thinking_level;
    let connected = matches!(s.conn, Conn::Live | Conn::Reconnecting { .. });
    let mut block = section(i18n::t(cx, "thinking"), cx);
    if !connected {
        block = block.child(hint(i18n::t(cx, "settings_need_session"), cx));
    }
    block.child(
        row(i18n::t(cx, "settings_thinking_detail"), None, cx).child(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .gap_1()
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .p_1()
                .children(levels.into_iter().map(|level| {
                    let slug = level_slug(level);
                    seg(
                        gpui::ElementId::Name(SharedString::from(format!("think-{slug}"))),
                        SharedString::from(slug),
                        current == Some(level),
                        view,
                        cx,
                        move |shell, cx| {
                            shell
                                .slot()
                                .state
                                .update(cx, |s, cx| s.set_thinking(level, cx));
                        },
                    )
                })),
        ),
    )
}

fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .text_xs()
        .text_color(colors.fg_subtle)
        .child(text.into().to_string())
}

// ---------------------------------------------------------------------------
// 模型设置（可编辑 pi 启动默认值 + 提供商登录管理）
// ---------------------------------------------------------------------------

fn models_page(
    shell: &PidoApp,
    snapshot: &SettingsSnapshot,
    view: &Entity<PidoApp>,
    cx: &App,
) -> Div {
    // Only what is actually set up: a stored credential, or a provider whose
    // check passes right now (env-var-backed).
    let mut providers: Vec<String> = snapshot
        .auth_credentials
        .iter()
        .map(|(provider, _)| provider.clone())
        .chain(snapshot.ready_providers.iter().cloned())
        .collect();
    providers.sort();
    providers.dedup();

    // The manager fills the pane: left column lists providers with the add
    // button pinned at the bottom, the right pane shows the selection's
    // detail; the add-provider picker floats over both when open.
    let manager = div()
        .flex_1()
        .min_h_0()
        .flex()
        .gap_4()
        .child(provider_column(shell, snapshot, &providers, view, cx))
        .child(provider_detail(shell, snapshot, view, cx));

    // Reveal buttons for the backing files, plus a sign-in status refresh.
    let agent_dir = snapshot
        .agent_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    let auth_path = agent_dir.join("auth.json");
    let auth_reveal = if auth_path.is_file() {
        auth_path
    } else {
        agent_dir.clone()
    };
    let models_path = agent_dir.join("models.json");
    let models_reveal = if models_path.is_file() {
        models_path
    } else {
        agent_dir.clone()
    };
    let buttons = div()
        .flex_none()
        .flex()
        .gap_2()
        .child(
            Button::new("open-auth", i18n::t(cx, "open_auth_config"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _, _| crate::state::reveal_in_folder(&auth_reveal)),
        )
        .child(
            Button::new("open-models", i18n::t(cx, "open_models_config"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _, _| crate::state::reveal_in_folder(&models_reveal)),
        )
        .child(
            Button::new("provider-refresh", i18n::t(cx, "provider_refresh"))
                .variant(ButtonVariant::Secondary)
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |shell, cx| shell.refresh_providers(cx));
                    }
                }),
        );

    // The manager takes the whole pane; the login card (when a flow runs)
    // and the file buttons ride under it.
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_4()
        .child(manager)
        .child(oauth_login_area(shell, view, cx))
        .child(buttons)
}

/// The tile before a provider's name: its own logo where one is bundled
/// (see `brand::provider_icon`), a letter standing in where none is.
fn provider_tile(provider: &str, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    let tile = div()
        .flex_none()
        .size(px(24.))
        .rounded(px(6.))
        .items_center()
        .justify_center();
    match crate::brand::provider_icon(provider, cx.theme().is_dark()) {
        Some(icon) => tile.child(
            gpui::img(icon)
                .size(px(24.))
                .object_fit(gpui::ObjectFit::Contain),
        ),
        None => {
            let label = config::provider_display_name(provider);
            tile.bg(colors.info_subtle)
                .text_color(colors.info)
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .child(label.chars().next().unwrap_or_default().to_string())
        }
    }
}

/// The manager's left column: the set-up providers, the add button pinned
/// at the bottom.
fn provider_column(
    shell: &PidoApp,
    snapshot: &SettingsSnapshot,
    providers: &[String],
    view: &Entity<PidoApp>,
    cx: &App,
) -> Div {
    let colors = &cx.theme().colors;
    // The rows must be children of the scroll div itself: an empty
    // flex-growing list beside them swallows the whole column height and
    // pushes every row out of view once the manager fills the pane.
    let rows = div()
        .id("provider-list")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_1()
        .overflow_y_scroll()
        .children(providers.iter().map(|provider| {
            let selected = shell.models_selected.as_deref() == Some(provider.as_str());
            let ready = snapshot
                .ready_providers
                .iter()
                .any(|ready| ready == provider);
            let name = config::provider_display_name(provider);
            div()
                .id(gpui::ElementId::Name(SharedString::from(format!(
                    "prov-{provider}"
                ))))
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .when(selected, |row| row.bg(colors.selection))
                .when(!selected, |row| row.hover(|row| row.bg(colors.hover)))
                .child(provider_tile(provider, cx))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(if selected { colors.fg } else { colors.fg_muted })
                        .child(name.into_owned()),
                )
                .child(div().size(px(6.)).rounded_full().bg(if ready {
                    colors.success
                } else {
                    colors.fg_subtle
                }))
                .on_click({
                    let view = view.clone();
                    let provider = provider.clone();
                    move |_, _, cx| {
                        view.update(cx, |shell, cx| shell.select_provider(provider.clone(), cx));
                    }
                })
        }));
    let add_row = div()
        .id("open-provider-picker")
        .flex_none()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_1p5()
        .rounded_md()
        .cursor_pointer()
        .text_sm()
        .text_color(colors.fg_muted)
        .hover(|row| row.bg(colors.hover).text_color(colors.fg))
        .child(
            Icon::new(IconName::Plus)
                .size(IconSize::Sm)
                .color(colors.fg_subtle),
        )
        .child(i18n::t(cx, "models_add_provider").to_string())
        .on_click({
            let view = view.clone();
            move |_, _, cx| {
                view.update(cx, |shell, cx| shell.open_models_picker(cx));
            }
        });
    div()
        .flex_none()
        .w(px(190.))
        .flex()
        .flex_col()
        .gap_1()
        .border_r_1()
        .border_color(colors.border)
        .pr_3()
        .child(rows)
        .child(
            div()
                .flex_none()
                .border_t_1()
                .border_color(colors.border)
                .pt_2()
                .child(add_row),
        )
}

/// The right pane: the selected provider's detail. The add flow renders
/// over the whole manager (see the overlay in `models_page`), so this pane
/// stays the detail.
fn provider_detail(
    shell: &PidoApp,
    snapshot: &SettingsSnapshot,
    view: &Entity<PidoApp>,
    cx: &App,
) -> Div {
    let colors = &cx.theme().colors;
    let Some(provider) = shell.models_selected.clone() else {
        return div()
            .flex_1()
            .min_w_0()
            .child(hint(i18n::t(cx, "settings_no_providers"), cx));
    };
    let credential = snapshot
        .auth_credentials
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, kind)| kind.as_str());
    let ready = snapshot
        .ready_providers
        .iter()
        .any(|ready| ready == &provider);
    let is_oauth = config::OAUTH_PROVIDERS.contains(&provider.as_str());
    let display = config::provider_display_name(&provider);

    let (dot, status) = if ready {
        (colors.success, i18n::t(cx, "provider_connected"))
    } else {
        (colors.fg_subtle, i18n::t(cx, "provider_disconnected"))
    };
    let kind = match credential {
        Some("oauth") => i18n::t(cx, "cred_oauth"),
        Some(_) => i18n::t(cx, "cred_api_key"),
        None => i18n::t(cx, "cred_env"),
    };

    // The header's right side is the primary action plus the connection
    // status, per the reference layout (dot, status, button).
    let primary = if credential.is_some() {
        Button::new(
            gpui::ElementId::Name(SharedString::from(format!("logout-{provider}"))),
            i18n::t(cx, "provider_logout"),
        )
        .variant(ButtonVariant::Secondary)
        .on_click({
            let view = view.clone();
            let provider = provider.clone();
            move |_, _, cx| {
                view.update(cx, |shell, cx| {
                    shell.open_logout_confirm(provider.clone(), cx)
                });
            }
        })
    } else if is_oauth {
        Button::new(
            gpui::ElementId::Name(SharedString::from(format!("login-{provider}"))),
            i18n::t(cx, "provider_login"),
        )
        .variant(ButtonVariant::Secondary)
        .on_click({
            let view = view.clone();
            let provider = provider.clone();
            move |_, _, cx| {
                view.update(cx, |shell, cx| {
                    shell.start_oauth_login(provider.clone(), cx)
                });
            }
        })
    } else {
        Button::new("detail-no-action", i18n::t(cx, "provider_login"))
            .variant(ButtonVariant::Secondary)
            .disabled(true)
    };
    let mut pane = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .pl_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(provider_tile(&provider, cx))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.fg)
                        .child(display.into_owned()),
                )
                .child(
                    div()
                        .flex_none()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .bg(colors.info_subtle)
                        .text_color(colors.info)
                        .text_xs()
                        .child(kind.to_string()),
                )
                .child(div().flex_1())
                .child(primary)
                .child(div().size(px(8.)).rounded_full().bg(dot))
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.fg_muted)
                        .child(status.to_string()),
                ),
        );

    // Description line, matching pi's own provider-page wording, then the
    // default-provider control: a tag when this provider is the startup
    // default, an action when it is not.
    let is_default_provider = snapshot.setting_str("defaultProvider").as_deref() == Some(&provider);
    pane = pane.child(
        div()
            .text_sm()
            .text_color(colors.fg_muted)
            .child(if is_oauth {
                i18n::t(cx, "oauth_desc_sub").to_string()
            } else {
                i18n::t(cx, "api_key_desc_sub").to_string()
            }),
    );
    pane = pane.child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(if is_default_provider {
                div()
                    .flex_none()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .bg(colors.success_subtle)
                    .text_color(colors.success)
                    .text_xs()
                    .child(i18n::t(cx, "models_default_provider_tag").to_string())
                    .into_any_element()
            } else {
                Button::new(
                    gpui::ElementId::Name(SharedString::from(format!(
                        "default-provider-{provider}"
                    ))),
                    i18n::t(cx, "models_set_default_provider"),
                )
                .variant(ButtonVariant::Secondary)
                .on_click({
                    let view = view.clone();
                    let provider = provider.clone();
                    move |_, _, cx| {
                        view.update(cx, |shell, cx| {
                            shell.set_default_provider(provider.clone(), cx)
                        });
                    }
                })
                .into_any_element()
            }),
    );

    // Not configured key provider: a key field right here connects it (env
    // vars may already be doing the job — the status dot says so).
    if credential.is_none() && !is_oauth {
        pane = pane.child(
            row(i18n::t(cx, "settings_field_key"), None, cx)
                .child(password_field_child(shell.settings_key_input.clone()))
                .child(
                    Button::new(
                        gpui::ElementId::Name(SharedString::from(format!("save-key-{provider}"))),
                        i18n::t(cx, "save"),
                    )
                    .variant(ButtonVariant::Secondary)
                    .on_click({
                        let view = view.clone();
                        let provider = provider.clone();
                        move |_, _, cx| {
                            view.update(cx, |shell, cx| {
                                shell.save_provider_key(provider.clone(), cx)
                            });
                        }
                    }),
                ),
        );
    }

    // An env-var-backed provider without a stored credential: say where the
    // credential lives so sign-out's absence reads as intended.
    if credential.is_none() {
        pane = pane.child(hint(i18n::t(cx, "cred_env_hint"), cx));
    }

    // The provider's models, each with the startup-default pick and a
    // per-model thinking level (pi's `modelThinkingLevels`).
    let models = snapshot
        .agent_dir
        .as_deref()
        .map(|dir| config::provider_models(dir, &provider))
        .unwrap_or_default();
    let default_model = snapshot.setting_str("defaultModel");
    let mut models_block = div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(section(i18n::t(cx, "models_section"), cx));
    if models.is_empty() {
        models_block = models_block.child(hint(i18n::t(cx, "models_empty_hint"), cx));
    } else {
        let mut rows = div()
            .id("provider-models")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .overflow_y_scroll();
        for (model_id, model_name) in models {
            let is_default_model = default_model.as_deref() == Some(model_id.as_str());
            let level = snapshot
                .model_thinking(&provider, &model_id)
                .unwrap_or_else(|| i18n::t(cx, "models_thinking_default").to_string());
            rows = rows.child(
                row(SharedString::from(model_name.clone()), None, cx)
                    .child(if is_default_model {
                        div()
                            .flex_none()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(colors.success_subtle)
                            .text_color(colors.success)
                            .text_xs()
                            .child(i18n::t(cx, "models_default_model_tag").to_string())
                            .into_any_element()
                    } else {
                        Button::new(
                            gpui::ElementId::Name(SharedString::from(format!(
                                "default-model-{provider}-{model_id}"
                            ))),
                            i18n::t(cx, "models_set_default_model"),
                        )
                        .variant(ButtonVariant::Secondary)
                        .on_click({
                            let view = view.clone();
                            let provider = provider.clone();
                            let model_id = model_id.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| {
                                    shell.set_default_model(provider.clone(), model_id.clone(), cx)
                                });
                            }
                        })
                        .into_any_element()
                    })
                    .child({
                        let view = view.clone();
                        let provider = provider.clone();
                        let model_id = model_id.clone();
                        DropdownMenu::new(
                            gpui::ElementId::Name(SharedString::from(format!(
                                "thinking-{provider}-{model_id}"
                            ))),
                            SharedString::from(format!("{} {level}", i18n::t(cx, "thinking"))),
                            {
                                let mut menu = ely_gpui_component::menus::Menu::new();
                                for candidate in config::DEFAULT_THINKING_LEVELS {
                                    let checked = *candidate == level;
                                    menu = menu.item(
                                        ely_gpui_component::menus::MenuItem::radio(
                                            SharedString::from(*candidate),
                                            checked,
                                        )
                                        .on_click({
                                            let view = view.clone();
                                            let provider = provider.clone();
                                            let model_id = model_id.clone();
                                            let level = level.to_string();
                                            move |_, cx| {
                                                view.update(cx, |shell, cx| {
                                                    shell.set_model_thinking(
                                                        provider.clone(),
                                                        model_id.clone(),
                                                        level.clone(),
                                                        cx,
                                                    )
                                                });
                                            }
                                        }),
                                    );
                                }
                                menu
                            },
                        )
                    }),
            );
        }
        models_block = models_block.child(rows);
    }
    pane = pane.child(models_block);
    pane
}

/// The login card mounts under the manager while a flow runs (or has just
/// finished); nothing renders otherwise.
fn oauth_login_area(shell: &PidoApp, view: &Entity<PidoApp>, cx: &App) -> Div {
    div().when(shell.oauth_login.is_some(), |area| {
        area.child(oauth_login_card(shell, view, cx))
    })
}

/// The add-provider picker as a root-level layer beside the settings
/// scrim: a search field over three sections (custom endpoint /
/// subscription OAuth / API key), or the form a clicked card opens.
/// `None` while the settings window is closed or the picker is shut.
pub fn models_picker_overlay_root(
    shell: &PidoApp,
    view: &Entity<PidoApp>,
    cx: &App,
) -> Option<AnyElement> {
    shell.settings_open?;
    if shell.models_picker == ModelsPicker::Closed {
        return None;
    }
    let snapshot = shell.settings_snapshot.as_ref()?;
    let colors = &cx.theme().colors;
    let query = shell
        .models_picker_input
        .as_ref()
        .map(|field| field.read(cx).text().trim().to_lowercase())
        .unwrap_or_default();
    let matches = |id: &str| {
        query.is_empty()
            || id.to_lowercase().contains(&query)
            || config::provider_display_name(id)
                .to_lowercase()
                .contains(&query)
    };

    let body: AnyElement = match &shell.models_picker {
        ModelsPicker::Closed => div().into_any_element(),
        ModelsPicker::List => {
            let counts: std::collections::HashMap<String, usize> = snapshot
                .agent_dir
                .as_deref()
                .map(config::model_counts)
                .unwrap_or_default()
                .into_iter()
                .collect();
            let custom_matches =
                query.is_empty() || "openai anthropic compatible custom".contains(&query);
            let mut list = div().flex().flex_col().gap_3();
            if custom_matches {
                list = list.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(picker_section_title(
                            i18n::t(cx, "picker_section_custom"),
                            cx,
                        ))
                        .child(
                            div()
                                .id("picker-card-custom")
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(colors.border)
                                .cursor_pointer()
                                .hover(|card| card.bg(colors.hover))
                                .child(
                                    div().flex().flex_col().child(
                                        div()
                                            .text_sm()
                                            .text_color(colors.fg)
                                            .child(i18n::t(cx, "picker_custom_card")),
                                    ),
                                )
                                .child(div().text_lg().text_color(colors.fg_subtle).child("+"))
                                .on_click({
                                    let view = view.clone();
                                    move |_, _, cx| {
                                        view.update(cx, |shell, cx| shell.pick_custom_provider(cx));
                                    }
                                }),
                        ),
                );
            }
            let oauth: Vec<&str> = config::OAUTH_PROVIDERS
                .iter()
                .copied()
                .filter(|id| matches(id))
                .collect();
            if !oauth.is_empty() {
                list =
                    list.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(picker_section_title(
                                i18n::t(cx, "picker_section_oauth"),
                                cx,
                            ))
                            .child(
                                div().grid().grid_cols(3).gap_2().children(
                                    oauth.iter().map(|id| picker_card(id, None, view, cx)),
                                ),
                            ),
                    );
            }
            let mut keys: Vec<&str> = config::KNOWN_PROVIDER_IDS
                .iter()
                .copied()
                .filter(|id| matches(id))
                .collect();
            keys.sort_by_key(|id| config::provider_display_name(id).to_string());
            if !keys.is_empty() {
                list =
                    list.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(picker_section_title(i18n::t(cx, "picker_section_key"), cx))
                            .child(div().grid().grid_cols(3).gap_2().children(keys.iter().map(
                                |id| {
                                    let count = counts.get(*id).map(|count| {
                                        i18n::t_arg(
                                            cx,
                                            "picker_models_count",
                                            "n",
                                            &count.to_string(),
                                        )
                                        .to_string()
                                    });
                                    picker_card(id, count, view, cx)
                                },
                            ))),
                    );
            }
            list.into_any_element()
        }
        ModelsPicker::Key { provider } => {
            picker_key_form(shell, provider, view, cx).into_any_element()
        }
        ModelsPicker::Custom => picker_custom_form(shell, view, cx).into_any_element(),
    };

    let is_list = shell.models_picker == ModelsPicker::List;
    let card = if is_list {
        div()
            .id("models-picker-card")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .mt(px(40.))
            .w(px(680.))
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .shadow_lg()
            .overflow_hidden()
            .child(
                div()
                    .border_b_1()
                    .border_color(colors.border)
                    .px_3()
                    .py_2()
                    .child(
                        shell
                            .models_picker_input
                            .clone()
                            .map(|field| {
                                Input::new(&field).size(ControlSize::Sm).into_any_element()
                            })
                            .unwrap_or_else(|| div().into_any_element()),
                    ),
            )
            // A definite height: the grid's scroll must have a bound to
            // scroll against, or the card grows past its clamps and the
            // page bleeds through.
            .child(
                div()
                    .id("models-picker-list")
                    .h(px(380.))
                    .overflow_y_scroll()
                    .p_3()
                    .child(body),
            )
    } else {
        div()
            .id("models-picker-card")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .mt(px(120.))
            .w(px(680.))
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .shadow_lg()
            .child(div().id("models-picker-form").p_4().child(body))
    };
    // The same two-layer shape as the settings scrim itself: the outer
    // div paints the dim and owns the click-away, an inner absolute layer
    // centers the card. Flex on the scrim broke its background paint.
    Some(
        div()
            .id("models-picker-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x00000080))
            .on_mouse_down(gpui::MouseButton::Left, {
                let view = view.downgrade();
                move |_, _, cx| {
                    view.update(cx, |shell, cx| shell.models_picker_back(cx))
                        .ok();
                }
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_start()
                    .justify_center()
                    .child(card),
            )
            .into_any_element(),
    )
}

/// A section label inside the picker.
fn picker_section_title(title: SharedString, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors.fg_subtle)
        .child(title.to_string())
}

/// One provider card in the picker grid: tile, display name, optional
/// count line.
fn picker_card(
    id: &str,
    meta: Option<String>,
    view: &Entity<PidoApp>,
    cx: &App,
) -> gpui::Stateful<Div> {
    let colors = &cx.theme().colors;
    let display = config::provider_display_name(id);
    div()
        .id(gpui::ElementId::Name(SharedString::from(format!(
            "picker-{id}"
        ))))
        .flex()
        .items_center()
        .justify_between()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .cursor_pointer()
        .hover(|card| card.bg(colors.hover))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(provider_tile(id, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .text_color(colors.fg)
                                .truncate()
                                .child(display.into_owned()),
                        )
                        .children(
                            meta.map(|meta| {
                                div().text_xs().text_color(colors.fg_subtle).child(meta)
                            }),
                        ),
                ),
        )
        .on_click({
            let view = view.clone();
            let id = id.to_string();
            move |_, _, cx| {
                view.update(cx, |shell, cx| shell.pick_provider(id.clone(), cx));
            }
        })
}

/// The API-key form a clicked key card opens, provider fixed.
fn picker_key_form(shell: &PidoApp, provider: &str, view: &Entity<PidoApp>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    let display = config::provider_display_name(provider);
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(provider_tile(provider, cx))
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.fg)
                        .child(display.into_owned()),
                ),
        )
        .child(form_key_field(
            i18n::t(cx, "settings_field_key"),
            shell.settings_key_input.clone(),
            cx,
        ))
        .child(hint(i18n::t(cx, "settings_field_key_hint"), cx))
        .child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("picker-back", i18n::t(cx, "picker_back"))
                        .variant(ButtonVariant::Ghost)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| shell.models_picker_back(cx));
                            }
                        }),
                )
                .child(
                    Button::new("picker-key-save", i18n::t(cx, "save"))
                        .variant(ButtonVariant::Secondary)
                        .on_click({
                            let view = view.clone();
                            let provider = provider.to_string();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| {
                                    shell.save_provider_key(provider.clone(), cx);
                                    shell.models_picker = ModelsPicker::Closed;
                                    cx.notify();
                                });
                            }
                        }),
                ),
        )
}

/// The custom-provider form: id, endpoint, protocol, model, key.
fn picker_custom_form(shell: &PidoApp, view: &Entity<PidoApp>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.fg)
                .child(i18n::t(cx, "picker_custom_card").to_string()),
        )
        .child(form_field(
            i18n::t(cx, "settings_field_provider"),
            shell.settings_new_provider_input.clone(),
            cx,
        ))
        .child(form_field(
            i18n::t(cx, "settings_field_base_url"),
            shell.settings_base_url_input.clone(),
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.fg_subtle)
                        .child(i18n::t(cx, "settings_field_api").to_string()),
                )
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [
                            ("openai-completions", "OpenAI 兼容"),
                            ("openai-responses", "OpenAI Responses"),
                            ("anthropic-messages", "Anthropic"),
                            ("google-generative-ai", "Google GenAI"),
                        ]
                        .iter()
                        .map(|(api, label)| {
                            seg(
                                gpui::ElementId::Name(SharedString::from(format!("pickapi-{api}"))),
                                SharedString::from(*label),
                                shell.settings_api_choice == *api,
                                view,
                                cx,
                                {
                                    let api = *api;
                                    move |shell, cx| {
                                        shell.settings_api_choice = api;
                                        cx.notify();
                                    }
                                },
                            )
                        }),
                    ),
                ),
        )
        .child(form_field(
            i18n::t(cx, "settings_field_model"),
            shell.settings_model_id_input.clone(),
            cx,
        ))
        .child(form_key_field(
            i18n::t(cx, "settings_field_key"),
            shell.settings_key_input.clone(),
            cx,
        ))
        .child(hint(i18n::t(cx, "settings_custom_hint"), cx))
        .child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("picker-custom-back", i18n::t(cx, "picker_back"))
                        .variant(ButtonVariant::Ghost)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| shell.models_picker_back(cx));
                            }
                        }),
                )
                .child(
                    Button::new("picker-custom-save", i18n::t(cx, "save"))
                        .variant(ButtonVariant::Secondary)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| shell.save_picker_form(cx));
                            }
                        }),
                ),
        )
}

/// A compact text field for inline edit rows. The entity lives on the shell
/// (created when the window opens, cleared when it closes); the fixed-width
/// wrapper does the sizing since `Input` has no styled geometry of its own.
fn field_child(field: Option<Entity<TextInput>>, _cx: &App) -> Div {
    div().w(px(240.)).child(match field {
        Some(field) => Input::new(&field).size(ControlSize::Sm).into_any_element(),
        None => div().child("-").into_any_element(),
    })
}

/// Same shape, but rendered as a password field (lock icon, eye toggle) —
/// API keys never show themselves by accident.
fn password_field_child(field: Option<Entity<TextInput>>) -> Div {
    div().w(px(240.)).child(match field {
        Some(field) => ely_gpui_component::forms::PasswordInput::new(&field)
            .size(ControlSize::Sm)
            .into_any_element(),
        None => div().child("-").into_any_element(),
    })
}

/// A dialog-form field: small label above, full-width input below. Row
/// layouts squeeze the label into nothing once the control is a seg group
/// or a long input, so dialog forms stack instead.
fn form_field(label: SharedString, field: Option<Entity<TextInput>>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(colors.fg_subtle)
                .child(label.to_string()),
        )
        .child(div().w_full().child(match field {
            Some(field) => Input::new(&field).size(ControlSize::Sm).into_any_element(),
            None => div().child("-").into_any_element(),
        }))
}

/// The dialog-form variant of the masked key input.
fn form_key_field(label: SharedString, field: Option<Entity<TextInput>>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(colors.fg_subtle)
                .child(label.to_string()),
        )
        .child(
            div().w_full().child(match field {
                Some(field) => ely_gpui_component::forms::PasswordInput::new(&field)
                    .size(ControlSize::Sm)
                    .into_any_element(),
                None => div().child("-").into_any_element(),
            }),
        )
}
/// The OAuth login's card: provider, live tail of pi's output, the sign-in
/// URL as a fallback if the browser did not open, and one answer line for
/// the flows that paste a code or pick a method. When the process is gone
/// the card shows the outcome with close/retry buttons.
fn oauth_login_card(shell: &PidoApp, view: &Entity<PidoApp>, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    let Some(login) = shell.oauth_login.as_ref() else {
        return div();
    };
    let running = login.running();
    let (status_color, status_text) = match &login.done {
        None => (colors.info, i18n::t(cx, "oauth_status_running").to_string()),
        Some(Ok(())) => (colors.success, i18n::t(cx, "oauth_status_done").to_string()),
        Some(Err(error)) => (
            colors.danger,
            format!("{} {error}", i18n::t(cx, "oauth_status_failed")),
        ),
    };
    let tail: Vec<String> = login.lines.iter().rev().take(6).rev().cloned().collect();
    let mut card = div()
        .flex()
        .flex_col()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.fg)
                        .child(
                            i18n::t_arg(cx, "oauth_login_to", "name", &login.provider).to_string(),
                        ),
                )
                .child(div().text_xs().text_color(status_color).child(status_text)),
        )
        .children(tail.iter().map(|line| {
            div()
                .text_xs()
                .font_family("monospace")
                .text_color(colors.fg_muted)
                .child(line.clone())
        }))
        .children(login.device.clone().map(|(uri, code)| {
            div()
                .text_xs()
                .text_color(colors.info)
                .child(i18n::t_arg(cx, "oauth_device_hint", "code", &code).to_string())
                .child(div().text_xs().text_color(colors.fg_subtle).child(uri))
        }))
        .children(login.url.clone().map(|url| {
            div()
                .text_xs()
                .text_color(colors.fg_subtle)
                .font_family("monospace")
                .child(url)
        }));

    if running {
        let mut controls = div().flex().items_center().gap_2();
        if let Some(field) = shell.settings_oauth_input.clone() {
            controls = controls
                .child(
                    div()
                        .w(px(280.))
                        .child(Input::new(&field).size(ControlSize::Sm)),
                )
                .child(
                    Button::new("oauth-send", i18n::t(cx, "oauth_send"))
                        .variant(ButtonVariant::Secondary)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| shell.send_oauth_login(cx));
                            }
                        }),
                );
        }
        controls = controls.child(
            Button::new("oauth-cancel", i18n::t(cx, "ext_cancel"))
                .variant(ButtonVariant::Ghost)
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |shell, cx| shell.cancel_oauth_login(cx));
                    }
                }),
        );
        card = card.child(controls);
    } else {
        let mut controls = div().flex().items_center().gap_2().child(
            Button::new("oauth-close", i18n::t(cx, "close"))
                .variant(ButtonVariant::Secondary)
                .on_click({
                    let view = view.clone();
                    move |_, _, cx| {
                        view.update(cx, |shell, cx| shell.close_oauth_login(cx));
                    }
                }),
        );
        // A failed flow (not one the user cancelled) keeps the old path
        // available: the built-in terminal runs the same command visibly.
        if matches!(login.done.as_ref(), Some(Err(_))) {
            controls = controls.child(
                Button::new("oauth-retry-terminal", i18n::t(cx, "oauth_retry_terminal"))
                    .variant(ButtonVariant::Secondary)
                    .on_click({
                        let view = view.clone();
                        let provider = login.provider.clone();
                        move |_, _, cx| {
                            view.update(cx, |shell, cx| {
                                shell.close_oauth_login(cx);
                                shell.login_provider(provider.clone(), cx);
                            });
                        }
                    }),
            );
        }
        card = card.child(controls);
    }
    card
}

// ---------------------------------------------------------------------------
// Skill 设置（开关写入对应 scope 的 settings.json）
// ---------------------------------------------------------------------------

fn skills_page(snapshot: &SettingsSnapshot, view: &Entity<PidoApp>, cx: &App) -> Div {
    let mut page = div().flex().flex_col().gap_4();
    let mut block = section(i18n::t(cx, "settings_installed_skills"), cx);
    if snapshot.skills.is_empty() {
        block = block.child(hint(i18n::t(cx, "settings_no_skills"), cx));
    }
    for (ix, skill) in snapshot.skills.iter().enumerate() {
        let switch = Switch::new(
            gpui::ElementId::Name(SharedString::from(format!("skill-sw-{ix}"))),
            skill.enabled,
        )
        .on_change({
            let view = view.clone();
            let skill = skill.clone();
            move |on, _, cx| {
                let skill = skill.clone();
                view.update(cx, |shell, cx| shell.set_skill_enabled(skill, on, cx));
            }
        });
        block = block.child(
            row(
                SharedString::from(skill.name.clone()),
                Some(SharedString::from(skill.description.clone())),
                cx,
            )
            .child(scope_tag(skill.scope, cx))
            .child(
                IconButton::new(
                    gpui::ElementId::Name(SharedString::from(format!("skill-reveal-{ix}"))),
                    IconName::Folder,
                )
                .variant(ButtonVariant::Ghost)
                .tooltip(i18n::t(cx, "reveal_in_folder"))
                .on_click({
                    let dir = skill.path.clone();
                    move |_, _, _| crate::state::reveal_in_folder(&dir)
                }),
            )
            .child(switch),
        );
    }
    page = page.child(block);
    page = page.child(hint(i18n::t(cx, "settings_restart_hint"), cx));

    if let Some(dir) = snapshot
        .agent_dir
        .clone()
        .map(|dir| dir.join("skills"))
        .filter(|dir| dir.is_dir())
    {
        page = page.child(
            div().flex().child(
                Button::new("open-skills", i18n::t(cx, "open_skills_dir"))
                    .variant(ButtonVariant::Secondary)
                    .on_click(move |_, _, _| crate::state::reveal_in_folder(&dir)),
            ),
        );
    }
    page
}

/// 用户/项目 tag for a resource row.
fn scope_tag(scope: Scope, cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(colors.info_subtle)
        .text_color(colors.info)
        .text_xs()
        .child(
            i18n::t(
                cx,
                match scope {
                    Scope::User => "scope_user",
                    Scope::Project => "scope_project",
                },
            )
            .to_string(),
        )
}

// ---------------------------------------------------------------------------
// 扩展设置（内置开关 + 配置条目移除 + 添加）
// ---------------------------------------------------------------------------

fn extensions_page(
    shell: &PidoApp,
    snapshot: &SettingsSnapshot,
    view: &Entity<PidoApp>,
    cx: &App,
) -> Div {
    let mut page = div().flex().flex_col().gap_4();

    let mut builtin_block = section(i18n::t(cx, "settings_builtin_extensions"), cx);
    for (ix, id) in BUILTIN_EXTENSIONS.iter().enumerate() {
        let (enabled, _) =
            config::builtin_extension_state(&snapshot.pi_settings, &snapshot.project_settings, id);
        let switch = Switch::new(
            gpui::ElementId::Name(SharedString::from(format!("builtin-sw-{ix}"))),
            enabled,
        )
        .on_change({
            let view = view.clone();
            let id = id.to_string();
            move |on, _, cx| {
                view.update(cx, |shell, cx| {
                    shell.set_builtin_extension_enabled(&id, on, cx)
                });
            }
        });
        builtin_block = builtin_block.child(
            row(SharedString::from(*id), None, cx)
                .child(builtin_tag(cx))
                .child(switch),
        );
    }
    page = page.child(builtin_block);

    let mut configured_block = section(i18n::t(cx, "settings_configured_extensions"), cx);
    if snapshot.extensions.is_empty() {
        configured_block = configured_block.child(hint(i18n::t(cx, "settings_no_extensions"), cx));
    }
    for (ix, entry) in snapshot.extensions.iter().enumerate() {
        let control = match entry.channel {
            // Array and package entries own their row: removing the entry is
            // the off switch, matching `pi remove`.
            ExtensionChannel::SettingArray | ExtensionChannel::Package => Button::new(
                gpui::ElementId::Name(SharedString::from(format!("ext-remove-{ix}"))),
                i18n::t(cx, "settings_ext_remove"),
            )
            .variant(ButtonVariant::Secondary)
            .on_click({
                let view = view.clone();
                let entry = entry.clone();
                move |_, _, cx| {
                    let entry = entry.clone();
                    view.update(cx, |shell, cx| shell.remove_extension(entry, cx));
                }
            })
            .into_any_element(),
            // Discovered folder files toggle like skills: an explicit
            // `+`/`-` override in the owning scope's settings.
            ExtensionChannel::Discovered => Switch::new(
                gpui::ElementId::Name(SharedString::from(format!("ext-sw-{ix}"))),
                entry.enabled,
            )
            .on_change({
                let view = view.clone();
                let entry = entry.clone();
                move |on, _, cx| {
                    let entry = entry.clone();
                    view.update(cx, |shell, cx| shell.set_extension_enabled(entry, on, cx));
                }
            })
            .into_any_element(),
        };
        configured_block = configured_block.child(
            row(SharedString::from(entry.source.clone()), None, cx)
                .child(scope_tag(entry.scope, cx))
                .child(control),
        );
    }
    page = page.child(configured_block);

    // Add a source: npm/git/https land in `packages`, local paths in
    // `extensions`, in the scope picked here.
    let mut add_block = section(i18n::t(cx, "settings_ext_add"), cx).child(
        row(
            i18n::t(cx, "settings_ext_add"),
            Some(i18n::t(cx, "settings_ext_add_detail")),
            cx,
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(field_child(shell.settings_ext_input.clone(), cx))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .gap_1()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors.border)
                        .p_1()
                        .child(seg(
                            "ext-scope-user",
                            i18n::t(cx, "scope_user"),
                            shell.ext_add_scope == Scope::User,
                            view,
                            cx,
                            ext_scope_click(Scope::User),
                        ))
                        .child(seg(
                            "ext-scope-project",
                            i18n::t(cx, "scope_project"),
                            shell.ext_add_scope == Scope::Project,
                            view,
                            cx,
                            ext_scope_click(Scope::Project),
                        )),
                )
                .child(
                    Button::new("ext-add", i18n::t(cx, "settings_add"))
                        .variant(ButtonVariant::Secondary)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |shell, cx| shell.add_extension(cx));
                            }
                        }),
                ),
        ),
    );
    add_block = add_block.child(hint(i18n::t(cx, "settings_restart_hint"), cx));
    page = page.child(add_block);

    if let Some(agent_dir) = snapshot.agent_dir.clone() {
        let settings_path = agent_dir.join("settings.json");
        let extensions_dir = agent_dir.join("extensions");
        let mut buttons = div().flex().gap_2().child(
            Button::new("open-ext-config", i18n::t(cx, "open_config_file"))
                .variant(ButtonVariant::Secondary)
                .on_click(move |_, _, _| crate::state::reveal_in_folder(&settings_path)),
        );
        if extensions_dir.is_dir() {
            buttons = buttons.child(
                Button::new("open-ext-dir", i18n::t(cx, "open_extensions_dir"))
                    .variant(ButtonVariant::Secondary)
                    .on_click(move |_, _, _| crate::state::reveal_in_folder(&extensions_dir)),
            );
        }
        page = page.child(buttons);
    }
    page
}

fn ext_scope_click(scope: Scope) -> impl Fn(&mut PidoApp, &mut gpui::Context<PidoApp>) + 'static {
    move |shell, cx| {
        shell.ext_add_scope = scope;
        cx.notify();
    }
}

fn builtin_tag(cx: &App) -> Div {
    let colors = &cx.theme().colors;
    div()
        .flex_none()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(colors.success_subtle)
        .text_color(colors.success)
        .text_xs()
        .child(i18n::t(cx, "settings_builtin_tag").to_string())
}
