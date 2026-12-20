// Release builds are the Windows GUI subsystem: a console-subsystem exe
// pops a stray console window when launched from a shortcut. Debug keeps
// the console so env_logger output stays visible under `cargo run`.
// Children spawned here (pi/node, probes) already pass CREATE_NO_WINDOW;
// the terminal tab runs on a ConPTY, so none of them grow a window either.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! pido: a desktop client for the Pi coding agent, built with GPUI and Ely.

mod brand;
mod i18n;
mod settings;
mod state;
mod ui;
mod update;
mod voice;

use ely_gpui_component::Assets;
use gpui::{App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

fn main() {
    env_logger::init();
    let settings = settings::Settings::load();
    gpui_platform::application()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            ely_gpui_component::init(cx).expect("Ely failed to start");
            cx.bind_keys([
                gpui::KeyBinding::new("escape", ui::app::Stop, None),
                // Dictation: with focus on the recording row (its
                // VoiceRecording key context), Enter and Space end the
                // capture instead of reaching the field underneath.
                gpui::KeyBinding::new("enter", ui::app::VoiceFinish, Some("VoiceRecording")),
                gpui::KeyBinding::new("space", ui::app::VoiceFinish, Some("VoiceRecording")),
                // The session menu's chords act on the open session.
                gpui::KeyBinding::new("ctrl-alt-p", ui::app::PinSession, None),
                gpui::KeyBinding::new("ctrl-alt-g", ui::app::RenameSession, None),
                gpui::KeyBinding::new("ctrl-alt-f", ui::app::ForkSession, None),
                gpui::KeyBinding::new("ctrl-shift-a", ui::app::ArchiveSession, None),
                gpui::KeyBinding::new("ctrl-f", ui::app::Find, None),
                gpui::KeyBinding::new("ctrl-k", ui::app::Palette, None),
            ]);
            // The terminal's own chords (copy/paste/clear/find) are scoped to
            // the terminal's focus, so they sit alongside the app's.
            ely_gpui_component::terminal::bind_keys(cx);
            settings::apply_theme_pref(settings.theme_pref(), cx);
            let start_locale = settings
                .locale
                .clone()
                .unwrap_or_else(|| i18n::ZH.to_string());
            i18n::init(cx, &start_locale);

            let (width, height) = settings
                .window
                .map(|w| (w.width, w.height))
                .unwrap_or((1280.0, 820.0));
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("pido".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(880.0), px(560.0))),
                ..Default::default()
            };
            cx.open_window(options, |window, cx| {
                let app = cx.new(ui::app::PidoApp::new);
                app.update(cx, |app, cx| app.setup(window, cx));
                app.update(cx, |app, cx| app.autoconnect(cx));
                let focus = app.read(cx).focus.clone();
                window.focus(&focus, cx);
                app
            })
            .expect("window failed to open");
            cx.activate(true);
        });
}
