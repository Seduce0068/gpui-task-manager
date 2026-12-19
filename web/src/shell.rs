//! Read-only browser shell: header, overview cards, process table, details panel
//! and status bar.
//!
//! All presentation state lives in [`tm_viewmodel::Dashboard`]; this module only
//! renders it and forwards user intentions as [`Command`] values, exactly like
//! the native shell. The differences are deliberate:
//!
//! - the browser is read-only, so no signal buttons exist and the platform is
//!   always reported as `supports_process_control = false`,
//! - data comes from [`tm_core::demo::DemoProbe`] or from the loopback agent,
//!   polled once per second by a single `cx.spawn` task,
//! - a small DOM hook (`body[data-gpui-proof]`, `document.title`) exposes the
//!   state to the headless-Chrome verification script, because everything else
//!   is drawn on a `<canvas>`.

mod dom;
mod input;
mod overview;
mod panels;
mod runtime;
mod table;
#[cfg(test)]
mod tests;

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use gpui::accesskit::{Live, Node, Role, Toggled};
use gpui::{
    AnyElement, Bounds, Context, Div, ElementInputHandler, EntityInputHandler, FocusHandle,
    KeyDownEvent, MouseButton, Pixels, Render, ScrollStrategy, Stateful, TextInputConfiguration,
    UTF16Selection, UniformListScrollHandle, Window, canvas, div, prelude::*, px, rgb,
    uniform_list,
};
use tm_core::demo::DemoProbe;
use tm_core::export::{snapshot_to_csv, snapshot_to_json};
use tm_core::format;
use tm_core::port::Section;
use tm_core::redact::RedactionIdentifiers;
use tm_core::{
    PlatformInfo, ProcessKey, ProcessSnapshot, ProcessStatus, SortDirection, SortKey, SystemProbe,
    SystemSnapshot, WindowVisibility,
};
use tm_viewmodel::{
    Command, DEFAULT_REFRESH_INTERVAL, Dashboard, EditOutcome, Effect, FILTER_PRESETS, FilterInput,
    FilterPresetId, MAX_REFRESH_INTERVAL, MIN_REFRESH_INTERVAL, StatusMessage,
};
#[cfg(target_family = "wasm")]
use wasm_bindgen::prelude::wasm_bindgen;

use crate::agent::{AgentClient, AgentConfig, onboarding_steps};
use crate::settings::{INTERVAL_PRESETS_MS, interval_label};
use crate::theme::*;
use crate::widgets::{
    accessible_metric_bar, accessible_pill, card, filter_preset_chip, h_flex, kv,
    process_sparkline, process_sparkline_value_text, section_title, sparkline, temperature_gauge,
    temperature_severity, trend_badge, usage_severity, v_flex,
};

const FONT_SANS: &str = "IBM Plex Sans";

/// Fixed layout constants (CSS px). The CDP verification script recomputes click
/// coordinates from these same numbers, so keep them in sync.
const HEADER_HEIGHT: f32 = 52.0;
/// 概要カードの高さ。システムカードは最大でホスト/稼働時間/プロセス + ディスク 2 件
/// （ラベル+バー）+ 温度 3 件（しきい値ゲージ: テキスト行+バー）を縦に並べるため、
/// 186 px では内容がはみ出してツールバーと重なる（Runtime Proof: 2026-11-16 の
/// スクリーンショットで確認）。CDP 検証スクリプトの座標定数と同期するため変更しない。
const OVERVIEW_HEIGHT: f32 = 260.0;
const TOOLBAR_HEIGHT: f32 = 36.0;
const STATUS_HEIGHT: f32 = 26.0;
const GAP: f32 = 12.0;
const ROOT_PAD: f32 = 12.0;

const COL_NAME: f32 = 170.0;
const COL_CPU: f32 = 68.0;
const COL_MEMORY: f32 = 84.0;
const COL_PID: f32 = 60.0;
const COL_USER: f32 = 96.0;
const COL_STATUS: f32 = 74.0;
const COL_THREADS: f32 = 64.0;
const DETAILS_WIDTH: f32 = 320.0;
const ROW_MENU_WIDTH: f32 = 220.0;
const ROW_MENU_HEIGHT: f32 = 116.0;
const ROW_MENU_MARGIN: f32 = 8.0;
/// 絞り込み欄の固定幅。CDP 検証のフォールバック座標（ROOT_PAD + 170）が
/// この中に収まる前提なので、プリセット行を追加しても変更しない。
const FILTER_BOX_WIDTH: f32 = 340.0;
/// 狭いビューポートで概要カードを 2×2 に折り返し、検索欄と詳細パネルを
/// 縮小するしきい値。1440×1000 の既定 CDP 幾何には影響しない。
const NARROW_VIEWPORT_WIDTH: f32 = 960.0;
const NARROW_FILTER_BOX_WIDTH: f32 = 220.0;
const MIN_DETAILS_WIDTH: f32 = 240.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct WebResponsiveLayout {
    narrow: bool,
    overview_columns: usize,
    filter_box_width: f32,
    details_width: f32,
}

fn web_responsive_layout(viewport_width: f32) -> WebResponsiveLayout {
    let narrow = viewport_width > 0.0 && viewport_width < NARROW_VIEWPORT_WIDTH;
    if narrow {
        WebResponsiveLayout {
            narrow: true,
            overview_columns: 2,
            filter_box_width: NARROW_FILTER_BOX_WIDTH,
            details_width: (viewport_width * 0.34).clamp(MIN_DETAILS_WIDTH, DETAILS_WIDTH),
        }
    } else {
        WebResponsiveLayout {
            narrow: false,
            overview_columns: 4,
            filter_box_width: FILTER_BOX_WIDTH,
            details_width: DETAILS_WIDTH,
        }
    }
}

/// Screen-reader-only status node mirrored into the DOM on wasm. The canvas
/// itself carries no semantics, so this is the browser-side `aria-live`
/// counterpart of the AccessKit status node in `status_bar()`.
const A11Y_LIVE_DOM_ID: &str = "tm-web-a11y-live";

/// 詳細パネルの選択プロセス CPU スパークラインの ElementId。`process_sparkline`
/// はフレーム内で一意な id を要求するため、固定値をここで共有する。
const PROCESS_CPU_SPARKLINE_ID: &str = "process-cpu-sparkline";
/// ツールバー中央のプリセット行（AccessibilityKit の Group 名も固定）。
const FILTER_PRESETS_GROUP_ID: &str = "filter-presets";

/// 既存の読み取り専用マーカーに使われている固定文言。headless 検証と aria の
/// 回帰を避けるため、`supports_process_control` の判定を追加しても変更しない。
const READONLY_PILL_ARIA: &str = "ブラウザ版ではプロセスを操作できません";
const READONLY_DETAIL_TEXT: &str =
    "ブラウザ版は読み取り専用です。プロセス操作（シグナル送信）は提供しません。";

/// `?agent=` 未指定の初回起動でデモモードを明示するための固定通知（R3-S05）。
///
/// `Dashboard::set_persistent_status` へ渡すため、トークン・ホスト名・
/// エージェント応答を一切含まない。`;` / 改行が無いので、将来この文言が
/// DOM フックへ鏡像されても `key=value;` の区切りを壊さない。
const DEMO_MODE_NOTICE: &str = "デモデータを表示しています。実データを見るには URL に ?agent=http://127.0.0.1:18787#token=<トークン> を指定してください";

/// ページ URL から接続設定を再読込したことを知らせる固定文言（R3-S04）。
const RELOAD_NOTICE: &str = "接続設定を再読込しました。エージェントへ再接続しています…";

/// スナップショットのエクスポート形式。ファイル名・MIME・アクセシブル名はすべて
/// 固定値で、ユーザー入力もエージェントトークンも含まない（DOM フックへ安全に
/// 書き出せるようにするため）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportFormat {
    Csv,
    Json,
}

impl ExportFormat {
    fn filename(self) -> &'static str {
        match self {
            Self::Csv => "gpui-task-manager-snapshot.csv",
            Self::Json => "gpui-task-manager-snapshot.json",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Csv => "text/csv;charset=utf-8",
            Self::Json => "application/json;charset=utf-8",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Json => "JSON",
        }
    }

    fn proof_value(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }
}

/// Fixed value written to the DOM proof's `menu=` field (R1-I19).
///
/// Never carries a process name, command, hostname or agent token, so adding
/// this field cannot break the redaction contract or the `key=value;` grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuProof {
    None,
    Open,
    Select,
    CopyPid,
}

impl MenuProof {
    fn proof_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Open => "open",
            Self::Select => "select",
            Self::CopyPid => "copy_pid",
        }
    }
}

/// State of the row context menu.
///
/// Only the numeric process identity is kept. Any text shown in the menu is
/// either fixed UI copy or the PID itself; agent-supplied strings are never
/// stored here or mirrored into the DOM proof.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowMenu {
    key: ProcessKey,
    index: usize,
    x: f32,
    y: f32,
}

/// How the shell gets its data.
enum DataSource {
    /// Deterministic synthetic data generated in the browser (`tm-core`).
    Demo(DemoProbe),
    /// Loopback `tm-agent` over HTTP (read-only).
    Live(Arc<AgentClient>),
}

/// Browser application state.
pub struct TaskManagerApp {
    dashboard: Dashboard,
    /// 絞り込み欄の編集状態（IME の未確定文字列を含む）。
    ///
    /// 確定済み文字列だけを `dashboard` に反映する。GPUI の
    /// [`EntityInputHandler`] から届く UTF-16 の編集はすべてここを通る。
    filter_input: FilterInput,
    source: DataSource,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    /// Number of processes on the agent's machine before `?limit=` truncation.
    live_total: Option<usize>,
    /// Last live-mode error, shown in the status bar and the table overlay.
    live_error: Option<String>,
    /// Whether the last live error was an auth rejection that needs the user to
    /// re-enter the URL / token. Mirrored into the DOM proof as `reconnect=`.
    reconnect_required: bool,
    /// Whether the currently displayed snapshot came from a fetch that failed
    /// afterwards. It is kept on screen (never replaced by demo data) but
    /// flagged as stale so the freshness boundary stays visible (R3-S01).
    stale: bool,
    /// Number of snapshots ingested (used by the DOM proof hook).
    ticks: u64,
    /// 直近のエクスポート形式。DOM フックの `export=` フィールドにのみ使い、
    /// スナップショット本文やトークンは保持しない。
    last_export: Option<ExportFormat>,
    /// 行コンテキストメニューの状態（R1-I19）。PID と行番号だけを保持する。
    row_menu: Option<RowMenu>,
    /// 直近のメニュー操作。DOM フックの `menu=` にのみ使う固定値。
    menu_proof: MenuProof,
    /// 起動時に読み込んだ設定（ネイティブ版専用の表示オプションを保存時に保持するため）。
    preserved_settings: tm_viewmodel::Settings,
}

use dom::*;
use input::*;
use panels::*;
use runtime::*;
