// The shell modules are compiled on native hosts too so their unit tests run in
// CI, but almost all of their items are only used under `target_family = "wasm"`.
// Allowing dead code at crate level keeps `cargo test` (native) warning-free
// without littering every wasm-only item with `#[cfg]`.
#![allow(dead_code, unused_imports)]
//! Browser (wasm) GPUI shell for the GPUI task manager.
//!
//! The shell is read-only by design: a browser cannot read `/proc`, so the data
//! comes either from the deterministic `tm_core::demo::DemoProbe` (default) or
//! from a loopback agent (`tm-agent`) via `GET /api/v1/snapshot`.
//!
//! Initialisation follows the spike in `../../poc-wasm/` (same project):
//! `gpui_web::WebPlatform` is built directly so that the CJK canvas fallback and
//! the browser `FetchHttpClient` can be installed; `gpui_platform::application()`
//! cannot configure either of them.

#![forbid(unsafe_code)]

#[cfg(target_family = "wasm")]
use std::borrow::Cow;

#[cfg(target_family = "wasm")]
use gpui::{App, Application, WindowOptions, prelude::*};

mod agent;
mod settings;
mod shell;
mod theme;
mod widgets;

#[cfg(target_family = "wasm")]
use shell::TaskManagerApp;

/// DOM id of the loading overlay declared in `index.html`.
pub const STARTUP_LOADING_DOM_ID: &str = "tm-web-loading";
/// DOM id of the startup-error overlay declared in `index.html`.
///
/// Deliberately distinct from `settings::SETTINGS_NOTICE_DOM_ID`, the shell's
/// `status-live` mirror and `body[data-gpui-proof]`: a boot failure must not
/// corrupt any of those contracts.
pub const STARTUP_ERROR_DOM_ID: &str = "tm-web-startup-error";
/// Fixed, redacted text written on a wasm initialisation failure.
///
/// No error detail, path, host name or token is echoed — only the console gets
/// the diagnostic. The text is also safe for the shell's `key=value;` hook.
pub const STARTUP_ERROR_TEXT: &str = "アプリの初期化に失敗しました。ページを再読込してください。問題が続く場合はブラウザのコンソールを確認してください。";

#[cfg(target_family = "wasm")]
fn load_fonts(cx: &App) -> anyhow::Result<()> {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf").as_slice()),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf").as_slice()),
    ];
    cx.text_system().add_fonts(fonts)
}

/// Set inside the `app.run` callback so no state is borrowed across its
/// (potentially `'static`) closure boundary.
#[cfg(target_family = "wasm")]
static WINDOW_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Removes both startup overlay nodes once the first window exists.
#[cfg(target_family = "wasm")]
fn mark_startup_ready() {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    if let Some(loading) = document.get_element_by_id(STARTUP_LOADING_DOM_ID) {
        loading.remove();
    }
    if let Some(error) = document.get_element_by_id(STARTUP_ERROR_DOM_ID) {
        error.remove();
    }
}

/// Publishes a fixed, redacted boot failure into the dedicated error node.
///
/// This is additive: it never touches `body[data-gpui-proof]`, the settings
/// notice node or the shell's `aria-live` mirror, so an empty canvas never
/// masquerades as a successful start.
///
/// When the static `#tm-web-startup-error` node is absent (for example it
/// was removed by an earlier cleanup) a replacement node is created and
/// appended to `document.body`, so the failure is still visible instead of
/// being dropped silently.
#[cfg(target_family = "wasm")]
fn publish_startup_error_dom() {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    if let Some(loading) = document.get_element_by_id(STARTUP_LOADING_DOM_ID) {
        loading.remove();
    }
    let error = match document.get_element_by_id(STARTUP_ERROR_DOM_ID) {
        Some(error) => error,
        None => {
            let Ok(element) = document.create_element("div") else {
                return;
            };
            if element.set_attribute("id", STARTUP_ERROR_DOM_ID).is_err() {
                return;
            }
            let _ = element.set_attribute("role", "alert");
            let Some(body) = document.body() else {
                return;
            };
            if body.append_child(&element).is_err() {
                return;
            }
            element
        }
    };
    if error.text_content().as_deref() != Some(STARTUP_ERROR_TEXT) {
        error.set_text_content(Some(STARTUP_ERROR_TEXT));
    }
    let _ = error.remove_attribute("hidden");
}

/// GPUI のウィンドウ可視性を `tm_core` の表現へ写像する（R3 web wiring）。
///
/// `app/src/main.rs` と同じく 2 臂の明示 match とし、ワイルドカードは使わない。
/// GPUI 側に第三の variant が追加されたらここでコンパイルエラーにして、
/// 黙って `Visible` へ丸めることを防ぐ。gpui-kit の再公開を経由せず、
/// 独立 crate の `gpui` (`gpui-pre`) を直接参照する。
fn window_visibility_for(visibility: gpui::WindowVisibility) -> tm_core::WindowVisibility {
    match visibility {
        gpui::WindowVisibility::Visible => tm_core::WindowVisibility::Visible,
        gpui::WindowVisibility::Hidden => tm_core::WindowVisibility::Hidden,
    }
}

/// Launches the application and returns `true` when `app.run` itself
/// returned without panicking.
///
/// On wasm `Application::run` returns immediately (graphics initialisation
/// and window creation continue asynchronously), so the return value cannot
/// mean "the window exists": [`WINDOW_READY`] is set and the loading/error
/// overlays are cleared by the spawned task only after `window_task`
/// resolves successfully, and the error overlay is published there on
/// failure instead.
#[cfg(target_family = "wasm")]
fn run() -> bool {
    // WebPlatform を直接構築する理由:
    // 1. CJK を Canvas フォールバックで描画する `CanvasFontFallback::EmojiAndCjk` を有効にするため
    //    （既定の `Emoji` では日本語が描画されない）。
    // 2. ブラウザの Fetch API を使う HTTP クライアントを注入するため
    //    （`Application` の既定は NullHttpClient で fetch が失敗する）。
    let platform = std::rc::Rc::new(gpui_web::WebPlatform::new_with_backend_and_font_fallback(
        true,
        gpui_web::WebBackendPreference::Auto,
        gpui_web::CanvasFontFallback::EmojiAndCjk,
    ));
    let http_client = std::sync::Arc::new(platform.fetch_http_client());
    let app = Application::with_platform(platform).with_http_client(http_client);

    app.run(|cx: &mut App| {
        if let Err(error) = load_fonts(cx) {
            log::error!("フォントのロードに失敗: {error:#}");
        } else {
            log::info!("アプリケーションフォントをロードしました (IBM Plex Sans/Mono)");
        }

        let window_task = cx.open_window(WindowOptions::default(), |window, cx| {
            // gpui_platform_web が document の visibilitychange を GPUI の
            // WindowVisibility へ正規化済み（window.rs の
            // register_visibility_change / document_visibility）。web-sys で
            // 二重に購読すると真実源が分かれるため、初期値も変化もすべて
            // GPUI の Window から取る。web には probe がないため、可視性は
            // dashboard の表示状態だけへ渡す（agent 側伝播は別タスク）。
            let initial_visibility = window_visibility_for(window.visibility());
            cx.new(|cx| {
                let app = TaskManagerApp::new(window, cx, initial_visibility);
                // app/src/main.rs の on_window_closed と同じ Subscription
                // パターン（detach）。view は cx.new 内で弱参照を保持する。
                cx.observe_window_visibility(window, move |this, visibility, _window, cx| {
                    this.apply_window_visibility(window_visibility_for(visibility), cx);
                })
                .detach();
                app
            })
        });
        cx.spawn(async move |_cx| match window_task.await {
            Ok(_) => {
                WINDOW_READY.store(true, std::sync::atomic::Ordering::SeqCst);
                mark_startup_ready();
            }
            Err(error) => {
                log::error!("ウィンドウ作成に失敗: {error:#}");
                WINDOW_READY.store(false, std::sync::atomic::Ordering::SeqCst);
                publish_startup_error_dom();
            }
        })
        .detach();
    });
    true
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    // wasm の panic=abort では catch_unwind が効かないため、通常経路の
    // `publish_startup_error_dom()` を主たる保証として、ここは追加の保険。
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        gpui_platform::web_init();
        log::info!("tm-web: start()");
        run()
    }));
    match outcome {
        // `run()` returning only means the launch was handed to the async
        // platform; the spawned window task calls `mark_startup_ready()`
        // after `Ok` and `publish_startup_error_dom()` after `Err`.
        Ok(true) => {}
        Ok(false) => publish_startup_error_dom(),
        Err(_) => publish_startup_error_dom(),
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use crate::settings::SETTINGS_NOTICE_DOM_ID;

    #[test]
    fn startup_error_ids_are_distinct_from_other_dom_hooks() {
        assert_eq!(STARTUP_LOADING_DOM_ID, "tm-web-loading");
        assert_eq!(STARTUP_ERROR_DOM_ID, "tm-web-startup-error");
        assert_ne!(STARTUP_LOADING_DOM_ID, STARTUP_ERROR_DOM_ID);
        assert_ne!(STARTUP_ERROR_DOM_ID, SETTINGS_NOTICE_DOM_ID);
        assert_ne!(STARTUP_ERROR_DOM_ID, "data-gpui-proof");
        assert_ne!(STARTUP_ERROR_DOM_ID, "status-live");
    }

    #[test]
    fn startup_error_text_is_fixed_and_redacted() {
        assert!(STARTUP_ERROR_TEXT.contains("再読込"));
        assert!(!STARTUP_ERROR_TEXT.contains(';'));
        assert!(!STARTUP_ERROR_TEXT.contains('\n'));
        assert!(!STARTUP_ERROR_TEXT.contains("token="));
        assert!(!STARTUP_ERROR_TEXT.contains("http"));
        assert!(!STARTUP_ERROR_TEXT.contains("/home/"));
    }
}

#[cfg(test)]
mod modern_web_guidance_tests {
    const INDEX_HTML: &str = include_str!("../index.html");

    #[test]
    fn preserves_strict_csp_and_startup_hooks() {
        assert!(INDEX_HTML.contains("Content-Security-Policy"));
        assert!(INDEX_HTML.contains("default-src 'self'"));
        assert!(INDEX_HTML.contains("object-src 'none'"));
        assert!(INDEX_HTML.contains("base-uri 'none'"));
        assert!(INDEX_HTML.contains("id=\"tm-web-loading\""));
        assert!(INDEX_HTML.contains("id=\"tm-web-startup-error\""));
        assert!(INDEX_HTML.contains("role=\"status\""));
        assert!(INDEX_HTML.contains("aria-live=\"polite\""));
        assert!(INDEX_HTML.contains("role=\"alert\""));
    }

    #[test]
    fn adopts_modern_web_color_motion_contrast_and_layout_guards() {
        assert!(INDEX_HTML.contains("name=\"color-scheme\" content=\"dark light\""));
        assert!(INDEX_HTML.contains("color-scheme: dark light;"));
        assert!(INDEX_HTML.contains("prefers-color-scheme: light"));
        assert!(INDEX_HTML.contains("prefers-contrast: more"));
        assert!(INDEX_HTML.contains("prefers-reduced-motion: reduce"));
        assert!(INDEX_HTML.contains("overscroll-behavior: none;"));
        assert!(INDEX_HTML.contains("contain: layout style size;"));
        assert!(INDEX_HTML.contains("<main aria-label="));
        assert!(INDEX_HTML.contains("100dvh"));
    }
}
