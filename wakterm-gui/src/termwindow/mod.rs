#![allow(clippy::range_plus_one)]
use super::renderstate::*;
use super::utilsprites::RenderMetrics;
use crate::colorease::ColorEase;
use crate::customglyph::{
    Poly, HARNESS_ICON_AGY, HARNESS_ICON_AGY_POLY, HARNESS_ICON_CLAUDE, HARNESS_ICON_CLAUDE_POLY,
    HARNESS_ICON_CODEX, HARNESS_ICON_CODEX_POLY, HARNESS_ICON_DEVIN, HARNESS_ICON_DEVIN_POLY,
    HARNESS_ICON_ENDCHAT, HARNESS_ICON_ENDCHAT_POLY, HARNESS_ICON_GEMINI, HARNESS_ICON_GEMINI_POLY,
    HARNESS_ICON_GROK, HARNESS_ICON_GROK_POLY, HARNESS_ICON_MUSE, HARNESS_ICON_MUSE_POLY,
    HARNESS_ICON_OPENCODE, HARNESS_ICON_OPENCODE_POLY, HARNESS_ICON_PI, HARNESS_ICON_PI_POLY,
    HARNESS_ICON_QWEN, HARNESS_ICON_QWEN_POLY, HARNESS_ICON_ZCODE, HARNESS_ICON_ZCODE_POLY,
};
use crate::frontend::{front_end, try_front_end};
use crate::inputmap::InputMap;
use crate::overlay::{
    confirm_close_pane, confirm_close_tab, confirm_close_window, confirm_quit_program, launcher,
    start_overlay, start_overlay_pane, CopyModeParams, CopyOverlay, LauncherArgs, LauncherFlags,
    QuickSelectOverlay,
};
use crate::resize_increment_calculator::ResizeIncrementCalculator;
use crate::scripting::guiwin::GuiWin;
use crate::scrollbar::*;
use crate::selection::Selection;
use crate::shapecache::*;
use crate::tab_colors::assign_tab_colors;
use crate::tabbar::{TabBarItem, TabBarState};
use crate::termwindow::background::{
    load_background_image, reload_background_image, LoadedBackgroundLayer,
};
use crate::termwindow::keyevent::{KeyTableArgs, KeyTableState};
use crate::termwindow::modal::Modal;
use crate::termwindow::render::paint::AllowImage;
use crate::termwindow::render::{
    CachedLineState, LineQuadCacheKey, LineQuadCacheValue, LineToEleShapeCacheKey,
    LineToElementShapeItem,
};
use crate::termwindow::webgpu::WebGpuState;
use ::wakterm_term::input::{ClickPosition, MouseButton as TMB};
use ::window::*;
use anyhow::{anyhow, ensure, Context};
use config::keyassignment::{
    Confirmation, KeyAssignment, LauncherActionArgs, PaneDirection, Pattern, PromptInputLine,
    QuickSelectArguments, RotationDirection, SpawnCommand, SplitSize,
};
use config::window::WindowLevel;
use config::{
    configuration, AudibleBell, ConfigHandle, Dimension, DimensionContext, FrontEndSelection,
    GeometryOrigin, GuiPosition, TermConfig, WindowCloseConfirmation,
};
use lfucache::*;
use mlua::{FromLua, LuaSerdeExt, UserData, UserDataFields};
use mux::agent::AgentHarness;
use mux::pane::{
    CachePolicy, CloseReason, Pane, PaneId, Pattern as MuxPattern, PerformAssignmentResult,
};
use mux::renderable::RenderableDimensions;
use mux::tab::{
    PositionedPane, PositionedSplit, SplitDirection, SplitRequest, SplitSize as MuxSplitSize, Tab,
    TabId,
};
use mux::window::WindowId as MuxWindowId;
use mux::{Mux, MuxNotification, ShownAgentPane, ShownReplyCheck};
use mux_lua::MuxPane;
use smol::channel::Sender;
use smol::Timer;
use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, LinkedList};
use std::ops::Add;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termwiz::hyperlink::Hyperlink;
use termwiz::surface::SequenceNo;
use wakterm_dynamic::Value;
use wakterm_font::FontConfiguration;
use wakterm_term::color::ColorPalette;
use wakterm_term::input::LastMouseClick;
use wakterm_term::{Alert, Progress, StableRowIndex, TerminalConfiguration, TerminalSize};

pub mod background;
pub mod box_model;
pub mod charselect;
pub mod clipboard;
pub mod keyevent;
pub mod modal;
mod mouseevent;
pub mod palette;
pub mod paneselect;
mod prevcursor;
pub mod render;
pub mod resize;
mod selection;
pub mod spawn;
pub mod webgpu;
use crate::spawn::SpawnWhere;
use prevcursor::PrevCursorPos;

const ATLAS_SIZE: usize = 128;

fn tab_bar_position_override(
    overrides: &Value,
    at_bottom: bool,
    configured_at_bottom: bool,
) -> anyhow::Result<Value> {
    let mut overrides = match overrides {
        Value::Null => wakterm_dynamic::Object::default(),
        Value::Object(overrides) => overrides.clone(),
        value => {
            return Err(anyhow!(
                "window config overrides must be an object, got {}",
                value.variant_name()
            ));
        }
    };
    let key = Value::String("tab_bar_at_bottom".to_string());

    if at_bottom == configured_at_bottom {
        overrides.remove(&key);
    } else {
        overrides.insert(key, Value::Bool(at_bottom));
    }

    if overrides.is_empty() {
        Ok(Value::Null)
    } else {
        Ok(Value::Object(overrides))
    }
}

lazy_static::lazy_static! {
    static ref WINDOW_CLASS: Mutex<String> = Mutex::new(wakterm_gui_subcommands::DEFAULT_WINDOW_CLASS.to_owned());
    static ref POSITION: Mutex<Option<GuiPosition>> = Mutex::new(None);
}

pub const ICON_DATA: &'static [u8] = include_bytes!("../../../assets/icon/terminal.png");

pub fn set_window_position(pos: GuiPosition) {
    POSITION.lock().unwrap().replace(pos);
}

pub fn set_window_class(cls: &str) {
    *WINDOW_CLASS.lock().unwrap() = cls.to_owned();
}

pub fn get_window_class() -> String {
    WINDOW_CLASS.lock().unwrap().clone()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MouseCapture {
    UI,
    TerminalPane(PaneId),
}

/// Type used together with Window::notify to do something in the
/// context of the window-specific event loop
pub enum TermWindowNotif {
    InvalidateShapeCache,
    PerformAssignment {
        pane_id: PaneId,
        assignment: KeyAssignment,
        tx: Option<Sender<anyhow::Result<()>>>,
    },
    SetLeftStatus(String),
    SetRightStatus(String),
    GetDimensions(Sender<(Dimensions, WindowState)>),
    GetSelectionForPane {
        pane_id: PaneId,
        tx: Sender<String>,
    },
    GetEffectiveConfig(Sender<ConfigHandle>),
    FinishWindowEvent {
        name: String,
        again: bool,
    },
    GetConfigOverrides(Sender<wakterm_dynamic::Value>),
    SetConfigOverrides(wakterm_dynamic::Value),
    CancelOverlayForPane(PaneId),
    CancelOverlayForTab {
        tab_id: TabId,
        pane_id: Option<PaneId>,
    },
    MuxNotification(MuxNotification),
    EmitStatusUpdate,
    Apply(Box<dyn FnOnce(&mut TermWindow) + Send + Sync>),
    SwitchToMuxWindow(MuxWindowId),
    SetInnerSize {
        width: usize,
        height: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UIItemType {
    TabBar(TabBarItem),
    CloseTab(usize),
    AboveScrollThumb,
    ScrollThumb,
    BelowScrollThumb,
    Split(PositionedSplit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UIItem {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub item_type: UIItemType,
}

impl UIItem {
    pub fn hit_test(&self, x: isize, y: isize) -> bool {
        x >= self.x as isize
            && x <= (self.x + self.width) as isize
            && y >= self.y as isize
            && y <= (self.y + self.height) as isize
    }
}

#[derive(Clone, Default)]
pub struct SemanticZoneCache {
    seqno: SequenceNo,
    zones: Vec<StableRowIndex>,
}

pub struct OverlayState {
    pub pane: Arc<dyn Pane>,
    pub key_table_state: KeyTableState,
}

#[derive(Default)]
pub struct PaneState {
    /// If is_some(), the top row of the visible screen.
    /// Otherwise, the viewport is at the bottom of the
    /// scrollback.
    viewport: Option<StableRowIndex>,
    selection: Selection,
    /// If is_some(), rather than display the actual tab
    /// contents, we're overlaying a little internal application
    /// tab.  We'll also route input to it.
    pub overlay: Option<OverlayState>,

    bell_start: Option<Instant>,
    pub mouse_terminal_coords: Option<(ClickPosition, StableRowIndex)>,
}

/// Data used when synchronously formatting pane and window titles
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabHarnessIcon {
    Agy,
    Claude,
    Codex,
    Gemini,
    OpenCode,
    ZCode,
    Devin,
    Muse,
    Endchat,
    Grok,
    Qwen,
    Pi,
}

impl TabHarnessIcon {
    pub fn from_agent_harness(harness: AgentHarness) -> Option<Self> {
        match harness {
            AgentHarness::Agy => Some(Self::Agy),
            AgentHarness::Claude => Some(Self::Claude),
            AgentHarness::Codex => Some(Self::Codex),
            AgentHarness::Gemini => Some(Self::Gemini),
            AgentHarness::Opencode => Some(Self::OpenCode),
            AgentHarness::Zcode => Some(Self::ZCode),
            AgentHarness::Devin => Some(Self::Devin),
            AgentHarness::Muse => Some(Self::Muse),
            AgentHarness::Endchat => Some(Self::Endchat),
            AgentHarness::Grok => Some(Self::Grok),
            AgentHarness::Qwen => Some(Self::Qwen),
            AgentHarness::Pi => Some(Self::Pi),
            AgentHarness::Unknown => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::ZCode => "zcode",
            Self::Devin => "devin",
            Self::Muse => "muse",
            Self::Endchat => "endchat",
            Self::Grok => "grok",
            Self::Qwen => "qwen",
            Self::Pi => "pi",
        }
    }

    /// Every harness icon, in the order a tab's stacked icons are drawn.
    pub const STACK_ORDER: [Self; 12] = [
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::OpenCode,
        Self::Agy,
        Self::ZCode,
        Self::Devin,
        Self::Muse,
        Self::Endchat,
        Self::Grok,
        Self::Qwen,
        Self::Pi,
    ];

    /// This icon's place in `STACK_ORDER`.
    pub fn stack_index(self) -> u32 {
        match self {
            Self::Claude => 0,
            Self::Codex => 1,
            Self::Gemini => 2,
            Self::OpenCode => 3,
            Self::Agy => 4,
            Self::ZCode => 5,
            Self::Devin => 6,
            Self::Muse => 7,
            Self::Endchat => 8,
            Self::Grok => 9,
            Self::Qwen => 10,
            Self::Pi => 11,
        }
    }

    /// The shapes that draw this icon.
    pub fn polys(self) -> &'static [Poly] {
        match self {
            Self::Agy => HARNESS_ICON_AGY_POLY,
            Self::Claude => HARNESS_ICON_CLAUDE_POLY,
            Self::Codex => HARNESS_ICON_CODEX_POLY,
            Self::Gemini => HARNESS_ICON_GEMINI_POLY,
            Self::OpenCode => HARNESS_ICON_OPENCODE_POLY,
            Self::ZCode => HARNESS_ICON_ZCODE_POLY,
            Self::Devin => HARNESS_ICON_DEVIN_POLY,
            Self::Muse => HARNESS_ICON_MUSE_POLY,
            Self::Endchat => HARNESS_ICON_ENDCHAT_POLY,
            Self::Grok => HARNESS_ICON_GROK_POLY,
            Self::Qwen => HARNESS_ICON_QWEN_POLY,
            Self::Pi => HARNESS_ICON_PI_POLY,
        }
    }

    pub fn as_glyph(self) -> char {
        match self {
            Self::Agy => HARNESS_ICON_AGY,
            Self::Claude => HARNESS_ICON_CLAUDE,
            Self::Codex => HARNESS_ICON_CODEX,
            Self::Gemini => HARNESS_ICON_GEMINI,
            Self::OpenCode => HARNESS_ICON_OPENCODE,
            Self::ZCode => HARNESS_ICON_ZCODE,
            Self::Devin => HARNESS_ICON_DEVIN,
            Self::Muse => HARNESS_ICON_MUSE,
            Self::Endchat => HARNESS_ICON_ENDCHAT,
            Self::Grok => HARNESS_ICON_GROK,
            Self::Qwen => HARNESS_ICON_QWEN,
            Self::Pi => HARNESS_ICON_PI,
        }
    }
}

/// Data used when synchronously formatting pane and window titles
#[derive(Debug, Clone)]
pub struct TabInformation {
    pub tab_id: TabId,
    pub tab_index: usize,
    pub is_active: bool,
    pub is_last_active: bool,
    pub active_pane: Option<PaneInformation>,
    pub harness_icons: Vec<TabHarnessIcon>,
    pub needs_attention: bool,
    /// Whether the tab's agents are all working, none waiting for the user.
    pub agents_working: bool,
    /// Whether an agent in the tab waits for the user, and its latest reply
    /// was already reviewed.
    pub agents_reviewed: bool,
    pub assigned_color: Option<config::RgbaColor>,
    pub window_id: MuxWindowId,
    pub effective_title: String,
    pub tab_title: String,
}

impl TabInformation {
    pub fn effective_title(&self) -> String {
        if !self.effective_title.is_empty() {
            self.effective_title.clone()
        } else {
            self.active_pane
                .as_ref()
                .map(|pane| pane.title.clone())
                .unwrap_or_default()
        }
    }
}

impl UserData for TabInformation {
    fn add_fields<'lua, F: UserDataFields<'lua, Self>>(fields: &mut F) {
        fields.add_field_method_get("tab_id", |_, this| Ok(this.tab_id));
        fields.add_field_method_get("tab_index", |_, this| Ok(this.tab_index));
        fields.add_field_method_get("is_active", |_, this| Ok(this.is_active));
        fields.add_field_method_get("is_last_active", |_, this| Ok(this.is_last_active));
        fields.add_field_method_get("active_pane", |_, this| {
            if let Some(pane) = &this.active_pane {
                Ok(Some(pane.clone()))
            } else {
                Ok(None)
            }
        });
        fields.add_field_method_get("harness_icon", |_, this| {
            Ok(this
                .harness_icons
                .first()
                .map(|icon| icon.as_str().to_string()))
        });
        fields.add_field_method_get("harness_icons", |_, this| {
            Ok(this
                .harness_icons
                .iter()
                .map(|icon| icon.as_str().to_string())
                .collect::<Vec<_>>())
        });
        fields.add_field_method_get("needs_attention", |_, this| Ok(this.needs_attention));
        fields.add_field_method_get("agents_working", |_, this| Ok(this.agents_working));
        fields.add_field_method_get("agents_reviewed", |_, this| Ok(this.agents_reviewed));
        fields.add_field_method_get("assigned_color", |_, this| {
            Ok(this.assigned_color.map(String::from))
        });
        fields.add_field_method_get("effective_title", |_, this| Ok(this.effective_title()));
        fields.add_field_method_get("panes", |_, this| {
            let mux = Mux::get();
            let mut panes = vec![];
            if let Some(tab) = mux.get_tab(this.tab_id) {
                panes = tab
                    .iter_panes()
                    .iter()
                    .map(TermWindow::pos_pane_to_pane_info)
                    .collect();
            }
            Ok(panes)
        });
        fields.add_field_method_get("window_id", |_, this| Ok(this.window_id));
        fields.add_field_method_get("tab_title", |_, this| Ok(this.tab_title.clone()));
        fields.add_field_method_get("window_title", |_, this| {
            let mux = Mux::get();
            let window = mux.get_window(this.window_id).ok_or_else(|| {
                mlua::Error::external(format!("window {} not found", this.window_id))
            })?;
            Ok(window.get_title().to_string())
        });
    }
}

fn default_window_title(
    active_tab: Option<&TabInformation>,
    active_pane: Option<&PaneInformation>,
    num_tabs: usize,
) -> String {
    let zoom_prefix = if active_pane.is_some_and(|pane| pane.is_zoomed) {
        "[Z] "
    } else {
        ""
    };

    let title = active_tab
        .map(TabInformation::effective_title)
        .or_else(|| active_pane.map(|pane| pane.title.clone()))
        .unwrap_or_default();

    if title.is_empty() {
        return title;
    }

    match active_tab {
        Some(tab) if num_tabs > 1 => {
            format!(
                "{zoom_prefix}[{}/{}] {}",
                tab.tab_index + 1,
                num_tabs,
                title
            )
        }
        Some(_) | None => format!("{zoom_prefix}{title}"),
    }
}

/// Data used when synchronously formatting pane and window titles
#[derive(Debug, Clone)]
pub struct PaneInformation {
    pub pane_id: PaneId,
    pub pane_index: usize,
    pub is_active: bool,
    pub is_zoomed: bool,
    pub has_unseen_output: bool,
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
    pub pixel_width: usize,
    pub pixel_height: usize,
    pub title: String,
    pub user_vars: HashMap<String, String>,
    pub progress: Progress,
}

impl UserData for PaneInformation {
    fn add_fields<'lua, F: UserDataFields<'lua, Self>>(fields: &mut F) {
        fields.add_field_method_get("pane_id", |_, this| Ok(this.pane_id));
        fields.add_field_method_get("pane_index", |_, this| Ok(this.pane_index));
        fields.add_field_method_get("is_active", |_, this| Ok(this.is_active));
        fields.add_field_method_get("is_zoomed", |_, this| Ok(this.is_zoomed));
        fields.add_field_method_get("has_unseen_output", |_, this| Ok(this.has_unseen_output));
        fields.add_field_method_get("left", |_, this| Ok(this.left));
        fields.add_field_method_get("top", |_, this| Ok(this.top));
        fields.add_field_method_get("width", |_, this| Ok(this.width));
        fields.add_field_method_get("height", |_, this| Ok(this.height));
        fields.add_field_method_get("pixel_width", |_, this| Ok(this.pixel_width));
        fields.add_field_method_get("pixel_height", |_, this| Ok(this.pixel_height));
        fields.add_field_method_get("progress", |lua, this| lua.to_value(&this.progress));
        fields.add_field_method_get("title", |_, this| Ok(this.title.clone()));
        fields.add_field_method_get("user_vars", |_, this| Ok(this.user_vars.clone()));
        fields.add_field_method_get("foreground_process_name", |_, this| {
            let mut name = None;
            if let Some(mux) = Mux::try_get() {
                if let Some(pane) = mux.get_pane(this.pane_id) {
                    name = pane.get_foreground_process_name(CachePolicy::AllowStale);
                }
            }
            match name {
                Some(name) => Ok(name),
                None => Ok("".to_string()),
            }
        });
        fields.add_field_method_get("tty_name", |_, this| {
            let mut name = None;
            if let Some(mux) = Mux::try_get() {
                if let Some(pane) = mux.get_pane(this.pane_id) {
                    name = pane.tty_name();
                }
            }
            Ok(name)
        });
        fields.add_field_method_get("current_working_dir", |_, this| {
            if let Some(mux) = Mux::try_get() {
                if let Some(pane) = mux.get_pane(this.pane_id) {
                    return Ok(pane
                        .get_current_working_dir(CachePolicy::AllowStale)
                        .map(|url| url_funcs::Url { url }));
                }
            }
            Ok(None)
        });
        fields.add_field_method_get("domain_name", |_, this| {
            let mut name = None;
            if let Some(mux) = Mux::try_get() {
                if let Some(pane) = mux.get_pane(this.pane_id) {
                    let domain_id = pane.domain_id();
                    name = mux
                        .get_domain(domain_id)
                        .map(|dom| dom.domain_name().to_string());
                }
            }
            match name {
                Some(name) => Ok(name),
                None => Ok("".to_string()),
            }
        });
    }
}

#[derive(Default)]
pub struct TabState {
    /// If is_some(), rather than display the actual tab
    /// contents, we're overlaying a little internal application
    /// tab.  We'll also route input to it.
    pub overlay: Option<OverlayState>,
}

/// Manages the state/queue of lua based event handlers.
/// We don't want to queue more than 1 event at a time,
/// so we use this enum to allow for at most 1 executing
/// and 1 pending event.
#[derive(Copy, Clone, Debug)]
enum EventState {
    /// The event is not running
    None,
    /// The event is running
    InProgress,
    /// The event is running, and we have another one ready to
    /// run once it completes
    InProgressWithQueued(Option<PaneId>),
}

/// The tab next to `closed` in `shown`, the order the tab bar showed: the
/// first after it that is still among `current`, or else the nearest before
/// it.
fn activity_order_neighbor(shown: &[TabId], closed: TabId, current: &[TabId]) -> Option<TabId> {
    let position = shown.iter().position(|tab_id| *tab_id == closed)?;
    shown[position + 1..]
        .iter()
        .chain(shown[..position].iter().rev())
        .find(|tab_id| current.contains(tab_id))
        .copied()
}

/// The parked tabs with an agent turn completed after each was first seen
/// parked, in `parked` order. Records that time, `now` or a later turn
/// already known, for tabs seen parked for the first time, and forgets tabs
/// no longer parked and those it returns. An agent's earlier turns can
/// become known only later, as when a mux restart restores its tab under a
/// new ID before its transcript is read, so they are told apart by time.
fn tabs_whose_turn_ended(
    baselines: &mut HashMap<TabId, chrono::DateTime<chrono::Utc>>,
    parked: &[TabId],
    last_turns: &HashMap<TabId, chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<TabId> {
    baselines.retain(|tab_id, _| parked.contains(tab_id));
    let mut ended = vec![];
    for tab_id in parked {
        let latest = last_turns.get(tab_id).copied();
        match baselines.get(tab_id) {
            None => {
                baselines.insert(*tab_id, latest.map_or(now, |latest| latest.max(now)));
            }
            Some(baseline) if latest.is_some_and(|latest| latest > *baseline) => {
                baselines.remove(tab_id);
                ended.push(*tab_id);
            }
            Some(_) => {}
        }
    }
    ended
}

fn display_position(tab_ids: &[TabId], tab_id: Option<TabId>) -> Option<usize> {
    let tab_id = tab_id?;
    tab_ids.iter().position(|candidate| *candidate == tab_id)
}

pub struct TermWindow {
    pub window: Option<Window>,
    pub config: ConfigHandle,
    pub config_overrides: wakterm_dynamic::Value,
    /// Show this window's tabs by latest agent activity rather than in the
    /// shared tab order.
    tab_activity_order: bool,
    /// The tabs in the order the tab bar last showed them, and which of
    /// them was active, so that closing the active tab can pass the focus
    /// to its neighbor in that order.
    displayed_tab_ids: Vec<TabId>,
    displayed_active_tab: Option<TabId>,
    /// Unpark this window's parked tabs when one of their agents completes
    /// a turn, and since when each parked tab has been seen parked.
    unpark_on_turn_end: bool,
    parked_turn_baselines: HashMap<TabId, chrono::DateTime<chrono::Utc>>,
    /// Whether a rebuild of the tab bar and window title is queued.
    title_update_scheduled: bool,
    os_parameters: Option<parameters::Parameters>,
    /// When we most recently received keyboard focus
    pub focused: Option<Instant>,
    fonts: Rc<FontConfiguration>,
    /// Window dimensions and dpi
    pub dimensions: Dimensions,
    pub window_state: WindowState,
    pub resizes_pending: usize,
    is_repaint_pending: bool,
    pending_scale_changes: LinkedList<resize::ScaleChange>,
    /// Terminal dimensions
    terminal_size: TerminalSize,
    pub mux_window_id: MuxWindowId,
    pub mux_window_id_for_subscriptions: Arc<Mutex<MuxWindowId>>,
    /// `true` when the mux subscription must be unsubscribed from.
    /// This is done asynchronously to avoid races between mux events.
    mux_subscription_dead: Arc<AtomicBool>,
    pub render_metrics: RenderMetrics,
    render_state: Option<RenderState>,
    input_map: InputMap,
    /// If is_some, the LEADER modifier is active until the specified instant.
    leader_is_down: Option<std::time::Instant>,
    dead_key_status: DeadKeyStatus,
    key_table_state: KeyTableState,
    show_tab_bar: bool,
    show_scroll_bar: bool,
    tab_bar: TabBarState,
    fancy_tab_bar: Option<box_model::ComputedElement>,
    /// How opaque each tab's harness icon is drawn under a title that slid
    /// over it, by tab index, for the laid out fancy tab bar.
    fancy_tab_icon_opacity: std::collections::HashMap<usize, f32>,
    pub right_status: String,
    pub left_status: String,
    last_ui_item: Option<UIItem>,
    /// Tracks whether the current mouse-down event is part of click-focus.
    /// If so, we ignore mouse events until released
    is_click_to_focus_window: bool,
    last_mouse_coords: (usize, i64),
    window_drag_position: Option<MouseEvent>,
    current_mouse_event: Option<MouseEvent>,
    prev_cursor: PrevCursorPos,
    last_scroll_info: RenderableDimensions,

    tab_state: RefCell<HashMap<TabId, TabState>>,
    pane_state: RefCell<HashMap<PaneId, PaneState>>,
    semantic_zones: HashMap<PaneId, SemanticZoneCache>,

    window_background: Vec<LoadedBackgroundLayer>,

    current_modifier_and_leds: (Modifiers, KeyboardLedStatus),
    current_mouse_buttons: Vec<MousePress>,
    current_mouse_capture: Option<MouseCapture>,

    opengl_info: Option<String>,

    /// Keeps track of double and triple clicks
    last_mouse_click: Option<LastMouseClick>,

    /// The URL over which we are currently hovering
    current_highlight: Option<Arc<Hyperlink>>,

    quad_generation: usize,
    shape_generation: usize,
    shape_cache: RefCell<LfuCache<ShapeCacheKey, anyhow::Result<Rc<Vec<ShapedInfo>>>>>,
    line_to_ele_shape_cache: RefCell<LfuCache<LineToEleShapeCacheKey, LineToElementShapeItem>>,

    line_state_cache: RefCell<LfuCacheU64<Arc<CachedLineState>>>,
    next_line_state_id: u64,

    line_quad_cache: RefCell<LfuCache<LineQuadCacheKey, LineQuadCacheValue>>,

    last_status_call: Instant,
    cursor_blink_state: RefCell<ColorEase>,
    blink_state: RefCell<ColorEase>,
    rapid_blink_state: RefCell<ColorEase>,

    palette: Option<ColorPalette>,

    ui_items: Vec<UIItem>,
    dragging: Option<(UIItem, MouseEvent)>,

    modal: RefCell<Option<Rc<dyn Modal>>>,

    event_states: HashMap<String, EventState>,
    pub current_event: Option<Value>,
    has_animation: RefCell<Option<Instant>>,
    /// We use this to attempt to do something reasonable
    /// if we run out of texture space
    allow_images: AllowImage,
    scheduled_animation: RefCell<Option<Instant>>,

    created: Instant,
    pending_tab_switch_paint_trace: Option<(Instant, TabId, usize)>,
    /// The tab last painted, which `fit_newly_shown_tab` has checked.
    last_shown_tab: Option<TabId>,

    pub last_frame_duration: Duration,
    last_fps_check_time: Instant,
    num_frames: usize,
    pub fps: f32,

    connection_name: String,

    gl: Option<Rc<glium::backend::Context>>,
    webgpu: Option<Rc<WebGpuState>>,
    config_subscription: Option<config::ConfigSubscription>,
}

impl TermWindow {
    fn load_os_parameters(&mut self) {
        if let Some(ref window) = self.window {
            self.os_parameters = match window.get_os_parameters(&self.config, self.window_state) {
                Ok(os_parameters) => os_parameters,
                Err(err) => {
                    log::warn!("Error while getting OS parameters: {:#}", err);
                    None
                }
            };
        }
    }

    fn close_requested(&mut self, window: &Window) {
        let mux = Mux::get();
        match self.config.window_close_confirmation {
            WindowCloseConfirmation::NeverPrompt => {
                // Immediately kill the tabs and allow the window to close
                mux.kill_window(self.mux_window_id);
                window.close();
                front_end().forget_known_window(window);
            }
            WindowCloseConfirmation::AlwaysPrompt => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => {
                        mux.kill_window(self.mux_window_id);
                        window.close();
                        front_end().forget_known_window(window);
                        return;
                    }
                };

                let mux_window_id = self.mux_window_id;

                let can_close = mux
                    .get_window(mux_window_id)
                    .map_or(false, |w| w.can_close_without_prompting());
                if can_close {
                    mux.kill_window(self.mux_window_id);
                    window.close();
                    front_end().forget_known_window(window);
                    return;
                }
                let window = self.window.clone().unwrap();
                let (overlay, future) = start_overlay(self, &tab, move |tab_id, term| {
                    confirm_close_window(term, mux_window_id, window, tab_id)
                });
                self.assign_overlay(tab.tab_id(), overlay);
                promise::spawn::spawn(future).detach();

                // Don't close right now; let the close happen from
                // the confirmation overlay
            }
        }
    }

    fn focus_changed(&mut self, focused: bool, window: &Window) {
        log::trace!("Setting focus to {:?}", focused);
        log::trace!("focus_changed start focused={focused}");
        self.focused = if focused { Some(Instant::now()) } else { None };
        self.quad_generation += 1;
        self.load_os_parameters();
        log::trace!("focus_changed loaded os parameters focused={focused}");

        if self.focused.is_none() {
            self.last_mouse_click = None;
            self.current_mouse_buttons.clear();
            self.current_mouse_capture = None;
            self.is_click_to_focus_window = false;

            for state in self.pane_state.borrow_mut().values_mut() {
                state.mouse_terminal_coords.take();
            }
        }
        log::trace!("focus_changed updated mouse state focused={focused}");

        // Reset the cursor blink phase
        self.prev_cursor.bump();
        log::trace!("focus_changed bumped cursor focused={focused}");

        // force cursor to be repainted
        log::trace!("focus_changed invalidating window focused={focused}");
        window.invalidate();
        log::trace!("focus_changed invalidated window focused={focused}");

        if let Some(pane) = self.get_active_pane_or_overlay() {
            let pane_id = pane.pane_id();
            if focused {
                log::trace!(
                    "focus_changed recording focus for identity focused={focused} pane_id={pane_id}"
                );
                let mux = Mux::get();
                if let Some(client_id) = mux.active_identity() {
                    if let Err(err) = mux.set_focused_pane_for_client(client_id.as_ref(), pane_id) {
                        log::error!(
                            "focus_changed failed to record focus for current identity pane_id={pane_id}: {err:#}"
                        );
                    }
                }
                log::trace!(
                    "focus_changed recorded focus for identity focused={focused} pane_id={pane_id}"
                );
            }
            log::trace!(
                "focus_changed calling pane.focus_changed focused={focused} pane_id={pane_id}"
            );
            pane.focus_changed(focused);
            log::trace!(
                "focus_changed pane.focus_changed returned focused={focused} pane_id={pane_id}"
            );
        } else {
            log::trace!("focus_changed no active pane focused={focused}");
        }

        log::trace!("focus_changed updating title focused={focused}");
        self.update_title();
        log::trace!("focus_changed updated title focused={focused}");
        log::trace!("focus_changed emitting window-focus-changed focused={focused}");
        self.emit_window_event("window-focus-changed", None);
        log::trace!("focus_changed emitted window-focus-changed focused={focused}");
        log::trace!("focus_changed complete focused={focused}");
    }

    fn created(&mut self, ctx: RenderContext) -> anyhow::Result<()> {
        self.render_state = None;

        let render_info = ctx.renderer_info();
        self.opengl_info.replace(render_info.clone());

        match RenderState::new(ctx, &self.fonts, &self.render_metrics, ATLAS_SIZE) {
            Ok(render_state) => {
                log::debug!(
                    "OpenGL initialized! {} wakterm version: {}",
                    render_info,
                    config::wakterm_version(),
                );
                self.render_state.replace(render_state);
            }
            Err(err) => {
                log::error!("failed to create RenderState: {}", err);
            }
        }

        if self.render_state.is_none() {
            panic!("No OpenGL");
        }

        Ok(())
    }
}

impl TermWindow {
    pub async fn new_window(mux_window_id: MuxWindowId) -> anyhow::Result<()> {
        let config = configuration();
        let dpi = config.dpi.unwrap_or_else(|| ::window::default_dpi()) as usize;
        let fontconfig = Rc::new(FontConfiguration::new(Some(config.clone()), dpi)?);

        let mux = Mux::get();
        // A server's tab takes its size from this window, so it says nothing
        // about how large the window should be; such a window, like one with
        // no tab yet, starts at the configured size.
        let size = match mux
            .get_active_tab_for_window_for_current_identity(mux_window_id)
            .filter(|tab| !Self::is_mirrored(tab))
        {
            Some(tab) => tab.get_size(),
            None => config.initial_size(
                dpi as u32,
                Some(crate::cell_pixel_dims(&config, dpi as f64)?),
            ),
        };
        let physical_rows = size.rows as usize;
        let physical_cols = size.cols as usize;

        let render_metrics = RenderMetrics::new(&fontconfig)?;
        log::trace!("using render_metrics {:#?}", render_metrics);

        // Initially we have only a single tab, so take that into account
        // for the tab bar state.
        let show_tab_bar = config.enable_tab_bar && !config.hide_tab_bar_if_only_one_tab;
        let tab_bar_height = if show_tab_bar {
            Self::tab_bar_pixel_height_impl(&config, &fontconfig, &render_metrics)? as usize
        } else {
            0
        };

        let terminal_size = TerminalSize {
            rows: physical_rows,
            cols: physical_cols,
            pixel_width: (render_metrics.cell_size.width as usize * physical_cols),
            pixel_height: (render_metrics.cell_size.height as usize * physical_rows),
            dpi: dpi as u32,
        };

        if terminal_size != size {
            // DPI is different from the default assumed DPI when the mux
            // created the pty. We need to inform the kernel of the revised
            // pixel geometry now
            log::trace!(
                "Initial geometry was {:?} but dpi-adjusted geometry \
                        is {:?}; update the kernel pixel geometry for the ptys!",
                size,
                terminal_size,
            );
            if let Some(window) = mux.get_window(mux_window_id) {
                for tab in window.iter().filter(|tab| !Self::is_mirrored(tab)) {
                    tab.resize(terminal_size);
                }
            };
        }

        let h_context = DimensionContext {
            dpi: dpi as f32,
            pixel_max: terminal_size.pixel_width as f32,
            pixel_cell: render_metrics.cell_size.width as f32,
        };
        let padding_left = config.window_padding.left.evaluate_as_pixels(h_context) as usize;
        let padding_right = resize::effective_right_padding(&config, h_context) as usize;
        let v_context = DimensionContext {
            dpi: dpi as f32,
            pixel_max: terminal_size.pixel_height as f32,
            pixel_cell: render_metrics.cell_size.height as f32,
        };
        let padding_top = config.window_padding.top.evaluate_as_pixels(v_context) as usize;
        let padding_bottom = config.window_padding.bottom.evaluate_as_pixels(v_context) as usize;

        let mut dimensions = Dimensions {
            pixel_width: (terminal_size.pixel_width + padding_left + padding_right) as usize,
            pixel_height: ((terminal_size.rows * render_metrics.cell_size.height as usize)
                + padding_top
                + padding_bottom) as usize
                + tab_bar_height,
            dpi,
        };

        let border = Self::get_os_border_impl(&None, &config, &dimensions, &render_metrics);

        dimensions.pixel_height += (border.top + border.bottom).get() as usize;
        dimensions.pixel_width += (border.left + border.right).get() as usize;

        let window_background = load_background_image(&config, &dimensions, &render_metrics);

        log::trace!(
            "TermWindow::new_window called with mux_window_id {} {:?} {:?}",
            mux_window_id,
            terminal_size,
            dimensions
        );

        let render_state = None;

        let connection_name = Connection::get().unwrap().name();

        let myself = Self {
            created: Instant::now(),
            pending_tab_switch_paint_trace: None,
            last_shown_tab: None,
            connection_name,
            last_fps_check_time: Instant::now(),
            num_frames: 0,
            last_frame_duration: Duration::ZERO,
            fps: 0.,
            config_subscription: None,
            os_parameters: None,
            gl: None,
            webgpu: None,
            window: None,
            window_background,
            config: config.clone(),
            config_overrides: wakterm_dynamic::Value::default(),
            tab_activity_order: false,
            displayed_tab_ids: vec![],
            displayed_active_tab: None,
            unpark_on_turn_end: config.agent_unpark_on_turn_end,
            parked_turn_baselines: HashMap::new(),
            title_update_scheduled: false,
            palette: None,
            focused: None,
            mux_window_id,
            mux_window_id_for_subscriptions: Arc::new(Mutex::new(mux_window_id)),
            mux_subscription_dead: Arc::new(AtomicBool::new(false)),
            fonts: Rc::clone(&fontconfig),
            render_metrics,
            dimensions,
            window_state: WindowState::default(),
            resizes_pending: 0,
            is_repaint_pending: false,
            pending_scale_changes: LinkedList::new(),
            terminal_size,
            render_state,
            input_map: InputMap::new(&config),
            leader_is_down: None,
            dead_key_status: DeadKeyStatus::None,
            show_tab_bar,
            show_scroll_bar: config.enable_scroll_bar,
            tab_bar: TabBarState::default(),
            fancy_tab_bar: None,
            fancy_tab_icon_opacity: Default::default(),
            right_status: String::new(),
            left_status: String::new(),
            last_mouse_coords: (0, -1),
            window_drag_position: None,
            current_mouse_event: None,
            current_modifier_and_leds: Default::default(),
            prev_cursor: PrevCursorPos::new(),
            last_scroll_info: RenderableDimensions::default(),
            tab_state: RefCell::new(HashMap::new()),
            pane_state: RefCell::new(HashMap::new()),
            current_mouse_buttons: vec![],
            current_mouse_capture: None,
            last_mouse_click: None,
            current_highlight: None,
            quad_generation: 0,
            shape_generation: 0,
            shape_cache: RefCell::new(LfuCache::new(
                "shape_cache.hit.rate",
                "shape_cache.miss.rate",
                |config| config.shape_cache_size,
                &config,
            )),
            line_state_cache: RefCell::new(LfuCacheU64::new(
                "line_state_cache.hit.rate",
                "line_state_cache.miss.rate",
                |config| config.line_state_cache_size,
                &config,
            )),
            next_line_state_id: 0,
            line_quad_cache: RefCell::new(LfuCache::new(
                "line_quad_cache.hit.rate",
                "line_quad_cache.miss.rate",
                |config| config.line_quad_cache_size,
                &config,
            )),
            line_to_ele_shape_cache: RefCell::new(LfuCache::new(
                "line_to_ele_shape_cache.hit.rate",
                "line_to_ele_shape_cache.miss.rate",
                |config| config.line_to_ele_shape_cache_size,
                &config,
            )),
            last_status_call: Instant::now(),
            cursor_blink_state: RefCell::new(ColorEase::new(
                config.cursor_blink_rate,
                config.cursor_blink_ease_in,
                config.cursor_blink_rate,
                config.cursor_blink_ease_out,
                None,
            )),
            blink_state: RefCell::new(ColorEase::new(
                config.text_blink_rate,
                config.text_blink_ease_in,
                config.text_blink_rate,
                config.text_blink_ease_out,
                None,
            )),
            rapid_blink_state: RefCell::new(ColorEase::new(
                config.text_blink_rate_rapid,
                config.text_blink_rapid_ease_in,
                config.text_blink_rate_rapid,
                config.text_blink_rapid_ease_out,
                None,
            )),
            event_states: HashMap::new(),
            current_event: None,
            has_animation: RefCell::new(None),
            scheduled_animation: RefCell::new(None),
            allow_images: AllowImage::Yes,
            semantic_zones: HashMap::new(),
            ui_items: vec![],
            dragging: None,
            last_ui_item: None,
            is_click_to_focus_window: false,
            key_table_state: KeyTableState::default(),
            modal: RefCell::new(None),
            opengl_info: None,
        };

        let tw = Rc::new(RefCell::new(myself));
        let tw_event = Rc::clone(&tw);

        let mut x = None;
        let mut y = None;
        let mut origin = GeometryOrigin::default();

        if let Some(position) = mux
            .get_window(mux_window_id)
            .and_then(|window| window.get_initial_position().clone())
            .or_else(|| POSITION.lock().unwrap().take())
        {
            x.replace(position.x);
            y.replace(position.y);
            origin = position.origin;
        }

        let geometry = RequestedWindowGeometry {
            width: Dimension::Pixels(dimensions.pixel_width as f32),
            height: Dimension::Pixels(dimensions.pixel_height as f32),
            x,
            y,
            origin,
        };
        log::trace!("{:?}", geometry);

        let window = Window::new_window(
            &get_window_class(),
            "wakterm",
            geometry,
            Some(&config),
            Rc::clone(&fontconfig),
            move |event, window| {
                let mut tw = tw_event.borrow_mut();
                if let Err(err) = tw.dispatch_window_event(event, window) {
                    log::error!("dispatch_window_event: {:#}", err);
                }
            },
        )
        .await?;
        tw.borrow_mut().window.replace(window.clone());
        // A window whose first size event matched the size it was created
        // with resizes nothing, so record and report that size here.
        tw.borrow().report_window_size(false);

        Self::apply_icon(&window)?;

        let config_subscription = config::subscribe_to_config_reload({
            let window = window.clone();
            move || {
                window.notify(TermWindowNotif::Apply(Box::new(|tw| {
                    tw.config_was_reloaded()
                })));
                true
            }
        });

        let gl = match config.front_end {
            FrontEndSelection::WebGpu => None,
            _ => Some(window.enable_opengl().await?),
        };

        {
            let mut myself = tw.borrow_mut();
            let webgpu = match config.front_end {
                FrontEndSelection::WebGpu => Some(Rc::new(
                    WebGpuState::new(&window, dimensions, &config).await?,
                )),
                _ => None,
            };
            myself.config_subscription.replace(config_subscription);
            if config.use_resize_increments {
                window.set_resize_increments(
                    ResizeIncrementCalculator {
                        x: myself.render_metrics.cell_size.width as u16,
                        y: myself.render_metrics.cell_size.height as u16,
                        padding_left: padding_left,
                        padding_top: padding_top,
                        padding_right: padding_right,
                        padding_bottom: padding_bottom,
                        border: border,
                        tab_bar_height: tab_bar_height,
                    }
                    .into(),
                );
            }

            if let Some(gl) = gl {
                myself.gl.replace(Rc::clone(&gl));
                myself.created(RenderContext::Glium(Rc::clone(&gl)))?;
            }
            if let Some(webgpu) = webgpu {
                myself.webgpu.replace(Rc::clone(&webgpu));
                myself.created(RenderContext::WebGpu(Rc::clone(&webgpu)))?;
            }
            myself.load_os_parameters();
            window.show();
            myself.subscribe_to_pane_updates();
            myself.emit_window_event("window-config-reloaded", None);
            myself.emit_status_event();
        }

        crate::update::start_update_checker();
        front_end().record_known_window(window, mux_window_id);

        Ok(())
    }

    fn dispatch_window_event(
        &mut self,
        event: WindowEvent,
        window: &Window,
    ) -> anyhow::Result<bool> {
        log::debug!("{event:?}");
        match event {
            WindowEvent::Destroyed => {
                // Ensure that we cancel any overlays we had running, so
                // that the mux can empty out, otherwise the mux keeps
                // the TermWindow alive via the frontend even though
                // the window is gone and we'll linger forever.
                // <https://github.com/wakamex/wakterm/issues/3522>
                self.clear_all_overlays();
                Ok(false)
            }
            WindowEvent::CloseRequested => {
                self.close_requested(window);
                Ok(true)
            }
            WindowEvent::AppearanceChanged(appearance) => {
                log::debug!("Appearance is now {:?}", appearance);
                // This is a bit fugly; we get per-window notifications
                // for appearance changes which successfully updates the
                // per-window config, but we need to explicitly tell the
                // global config to reload, otherwise things that acces
                // the config via config::configuration() will see the
                // prior version of the config.
                // What's fugly about this is that we'll reload the
                // global config here once per window, which could
                // be nasty for folks with a lot of windows.
                // <https://github.com/wakamex/wakterm/issues/2295>
                config::reload();
                self.config_was_reloaded();
                Ok(true)
            }
            WindowEvent::PerformKeyAssignment(action) => {
                if let Some(pane) = self.get_active_pane_or_overlay() {
                    self.perform_key_assignment(&pane, &action)?;
                    window.invalidate();
                }
                Ok(true)
            }
            WindowEvent::FocusChanged(focused) => {
                // Turning to this window makes it the client in use, whose
                // size the tabs it shares with another client take.
                self.focus_changed(focused, window);
                if focused {
                    self.report_window_size(true);
                } else {
                    self.record_shown_size();
                }
                Ok(true)
            }
            WindowEvent::MouseEvent(event) => {
                self.mouse_event_impl(event, window);
                Ok(true)
            }
            WindowEvent::MouseLeave => {
                self.mouse_leave_impl(window);
                Ok(true)
            }
            WindowEvent::Resized {
                dimensions,
                window_state,
                live_resizing,
            } => {
                self.resize(dimensions, window_state, window, live_resizing);
                Ok(true)
            }
            WindowEvent::SetInnerSizeCompleted => {
                self.resizes_pending -= 1;
                if self.is_repaint_pending {
                    self.is_repaint_pending = false;
                    if self.webgpu.is_some() {
                        self.do_paint_webgpu()?;
                    } else {
                        self.do_paint(window);
                    }
                }
                self.apply_pending_scale_changes();
                Ok(true)
            }
            WindowEvent::AdviseModifiersLedStatus(modifiers, leds) => {
                self.current_modifier_and_leds = (modifiers, leds);
                self.update_title();
                window.invalidate();
                Ok(true)
            }
            WindowEvent::RawKeyEvent(event) => {
                self.raw_key_event_impl(event, window);
                Ok(true)
            }
            WindowEvent::KeyEvent(event) => {
                self.key_event_impl(event, window);
                Ok(true)
            }
            WindowEvent::AdviseDeadKeyStatus(status) => {
                if self.config.debug_key_events {
                    log::info!("DeadKeyStatus now: {:?}", status);
                } else {
                    log::trace!("DeadKeyStatus now: {:?}", status);
                }
                self.dead_key_status = status;
                self.update_title();
                // Ensure that we repaint so that any composing
                // text is updated
                window.invalidate();
                Ok(true)
            }
            WindowEvent::NeedRepaint => {
                if self.resizes_pending > 0 {
                    self.is_repaint_pending = true;
                    Ok(true)
                } else if self.webgpu.is_some() {
                    self.do_paint_webgpu()
                } else {
                    Ok(self.do_paint(window))
                }
            }
            WindowEvent::Notification(item) => {
                if let Ok(notif) = item.downcast::<TermWindowNotif>() {
                    self.dispatch_notif(*notif, window)
                        .context("dispatch_notif")?;
                }
                Ok(true)
            }
            WindowEvent::DroppedString(text) => {
                let pane = match self.get_active_pane_or_overlay() {
                    Some(pane) => pane,
                    None => return Ok(true),
                };
                pane.send_paste(text.as_str())?;
                Ok(true)
            }
            WindowEvent::DroppedUrl(urls) => {
                let pane = match self.get_active_pane_or_overlay() {
                    Some(pane) => pane,
                    None => return Ok(true),
                };
                let urls = urls
                    .iter()
                    .map(|url| self.config.quote_dropped_files.escape(&url.to_string()))
                    .collect::<Vec<_>>()
                    .join(" ")
                    + " ";
                pane.send_paste(urls.as_str())?;
                Ok(true)
            }
            WindowEvent::DroppedFile(paths) => {
                let pane = match self.get_active_pane_or_overlay() {
                    Some(pane) => pane,
                    None => return Ok(true),
                };
                let paths = paths
                    .iter()
                    .map(|path| {
                        self.config
                            .quote_dropped_files
                            .escape(&path.to_string_lossy())
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
                    + " ";
                pane.send_paste(&paths)?;
                Ok(true)
            }
            WindowEvent::DraggedFile(_) => Ok(true),
        }
    }

    fn do_paint(&mut self, window: &Window) -> bool {
        log::trace!(
            "do_paint start dims={}x{} resizes_pending={} repaint_pending={}",
            self.dimensions.pixel_width,
            self.dimensions.pixel_height,
            self.resizes_pending,
            self.is_repaint_pending
        );
        let gl = match self.gl.as_ref() {
            Some(gl) => gl,
            None => return false,
        };

        if gl.is_context_lost() {
            log::error!("opengl context was lost; should reinit");
            window.close();
            front_end().forget_known_window(window);
            return false;
        }

        log::trace!("do_paint creating frame");
        let mut frame = glium::Frame::new(
            Rc::clone(&gl),
            (
                self.dimensions.pixel_width as u32,
                self.dimensions.pixel_height as u32,
            ),
        );
        log::trace!("do_paint frame created");
        self.paint_impl(&mut RenderFrame::Glium(&mut frame));
        log::trace!("do_paint finishing frame");
        let ok = window.finish_frame(frame).is_ok();
        log::trace!("do_paint finish_frame complete ok={ok}");
        if ok {
            if let Some((started, tab_id, tab_idx)) = self.pending_tab_switch_paint_trace.take() {
                log::info!(
                    "tab_latency action=activate-tab-paint window_id={} tab_idx={} tab_id={} total_ms={:.1}",
                    self.mux_window_id,
                    tab_idx,
                    tab_id,
                    started.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
        ok
    }

    fn do_paint_webgpu(&mut self) -> anyhow::Result<bool> {
        self.webgpu.as_mut().unwrap().resize(self.dimensions);
        match self.do_paint_webgpu_impl() {
            Ok(ok) => Ok(ok),
            Err(err) => {
                match err.downcast_ref::<wgpu::SurfaceError>() {
                    Some(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                        self.webgpu.as_mut().unwrap().resize(self.dimensions);
                        return self.do_paint_webgpu_impl();
                    }
                    _ => {}
                }
                Err(err)
            }
        }
    }

    fn do_paint_webgpu_impl(&mut self) -> anyhow::Result<bool> {
        self.paint_impl(&mut RenderFrame::WebGpu);
        Ok(true)
    }

    fn dispatch_notif(&mut self, notif: TermWindowNotif, window: &Window) -> anyhow::Result<()> {
        fn chan_err<T>(e: smol::channel::TrySendError<T>) -> anyhow::Error {
            anyhow::anyhow!("{}", e)
        }

        // Checked once the notification is handled, which can change the
        // active tab.
        let reply_check = match &notif {
            TermWindowNotif::MuxNotification(n) => n.shown_reply_check(),
            _ => None,
        };
        match notif {
            TermWindowNotif::InvalidateShapeCache => {
                self.shape_generation += 1;
                self.shape_cache.borrow_mut().clear();
                self.invalidate_modal();
                window.invalidate();
            }
            TermWindowNotif::PerformAssignment {
                pane_id,
                assignment,
                tx,
            } => {
                let mux = Mux::get();
                let result = || -> anyhow::Result<()> {
                    // The CopyMode overlay doesn't exist in the mux, but aliases
                    // itself with the overlaid pane's pane_id.
                    // So we do a bit of fancy footwork here to resolve the overlay
                    // and use that if it has the same pane_id, but otherwise fall
                    // back to what we get from the mux.
                    // <https://github.com/wakamex/wakterm/issues/3209>
                    let active_pane = self
                        .get_active_pane_or_overlay()
                        .ok_or_else(|| anyhow!("there is no active pane!?"))?;
                    let pane = if active_pane.pane_id() == pane_id {
                        active_pane
                    } else {
                        mux.get_pane(pane_id)
                            .ok_or_else(|| anyhow!("pane id {} is not valid", pane_id))?
                    };
                    self.perform_key_assignment(&pane, &assignment)
                        .context("perform_key_assignment")?;
                    Ok(())
                }();
                window.invalidate();
                if let Some(tx) = tx {
                    tx.try_send(result).ok();
                }
            }
            TermWindowNotif::SetRightStatus(status) => {
                if status != self.right_status {
                    self.right_status = status;
                    self.update_title_post_status();
                } else {
                    self.schedule_next_status_update();
                }
            }
            TermWindowNotif::SetLeftStatus(status) => {
                if status != self.left_status {
                    self.left_status = status;
                    self.update_title_post_status();
                } else {
                    self.schedule_next_status_update();
                }
            }
            TermWindowNotif::GetDimensions(tx) => {
                tx.try_send((self.dimensions, self.window_state))
                    .map_err(chan_err)
                    .context("send GetDimensions response")?;
            }
            TermWindowNotif::GetEffectiveConfig(tx) => {
                tx.try_send(self.config.clone())
                    .map_err(chan_err)
                    .context("send GetEffectiveConfig response")?;
            }
            TermWindowNotif::FinishWindowEvent { name, again } => {
                self.finish_window_event(&name, again);
            }
            TermWindowNotif::GetConfigOverrides(tx) => {
                tx.try_send(self.config_overrides.clone())
                    .map_err(chan_err)
                    .context("send GetConfigOverrides response")?;
            }
            TermWindowNotif::SetConfigOverrides(value) => {
                if value != self.config_overrides {
                    self.config_overrides = value;
                    self.config_was_reloaded();
                }
            }
            TermWindowNotif::CancelOverlayForPane(pane_id) => {
                self.cancel_overlay_for_pane(pane_id);
            }
            TermWindowNotif::CancelOverlayForTab { tab_id, pane_id } => {
                self.cancel_overlay_for_tab(tab_id, pane_id);
            }
            TermWindowNotif::MuxNotification(n) => match n {
                MuxNotification::Alert {
                    alert: Alert::SetUserVar { name, value },
                    pane_id,
                } => {
                    self.emit_user_var_event(pane_id, name, value);
                }
                MuxNotification::WindowTitleChanged { .. }
                | MuxNotification::Alert {
                    alert:
                        Alert::OutputSinceFocusLost
                        | Alert::CurrentWorkingDirectoryChanged
                        | Alert::WindowTitleChanged(_)
                        | Alert::TabTitleChanged(_)
                        | Alert::IconTitleChanged(_)
                        | Alert::Progress(_),
                    ..
                } => {
                    self.update_title();
                }
                MuxNotification::Alert {
                    alert: Alert::PaletteChanged,
                    pane_id,
                } => {
                    // Shape cache includes color information, so
                    // ensure that we invalidate that as part of
                    // this overall invalidation for the palette
                    self.dispatch_notif(TermWindowNotif::InvalidateShapeCache, window)?;
                    self.mux_pane_output_event(pane_id);
                }
                MuxNotification::Alert {
                    alert: Alert::Bell,
                    pane_id,
                } => {
                    if !self.window_contains_pane(pane_id) {
                        return Ok(());
                    }

                    match self.config.audible_bell {
                        AudibleBell::SystemBeep => {
                            Connection::get().expect("on main thread").beep();
                        }
                        AudibleBell::Disabled => {}
                    }

                    log::trace!("Ding! (this is the bell) in pane {}", pane_id);
                    self.emit_window_event("bell", Some(pane_id));

                    let mut per_pane = self.pane_state(pane_id);
                    per_pane.bell_start.replace(Instant::now());
                    window.invalidate();
                }
                MuxNotification::Alert {
                    alert: Alert::ToastNotification { .. },
                    ..
                } => {}
                MuxNotification::TabAddedToWindow {
                    window_id: _,
                    tab_id,
                } => {
                    log::debug!("termwindow handling TabAddedToWindow tab_id={tab_id}");
                    let mux = Mux::get();
                    let mut size = self.terminal_size;
                    // A server's tab is sized by the server, which its client
                    // domain tells this window's size once the tab arrives.
                    if let Some(tab) = mux.get_tab(tab_id).filter(|tab| !Self::is_mirrored(tab)) {
                        // If we attached to a remote domain and loaded in
                        // a tab async, we need to fixup its size, either
                        // by resizing it or resizes ourselves.
                        // The strategy here is to adjust both by taking
                        // the maximal size in both horizontal and vertical
                        // dimensions and applying that. In practice that
                        // means that a new local client will resize larger
                        // to adjust to the size of an existing client.
                        let tab_size = tab.get_size();
                        size.rows = size.rows.max(tab_size.rows);
                        size.cols = size.cols.max(tab_size.cols);

                        if size.rows != self.terminal_size.rows
                            || size.cols != self.terminal_size.cols
                            || size.pixel_width != self.terminal_size.pixel_width
                            || size.pixel_height != self.terminal_size.pixel_height
                        {
                            self.set_window_size(size, window)?;
                        } else if tab_size.dpi == 0 {
                            log::debug!("fixup dpi in newly added tab");
                            tab.resize(self.terminal_size);
                        }
                    }
                }
                MuxNotification::PaneOutput(pane_id) => {
                    self.mux_pane_output_event(pane_id);
                }
                MuxNotification::WindowInvalidated(window_id) => {
                    log::debug!("termwindow handling WindowInvalidated window_id={window_id}");
                    self.activate_activity_order_neighbor_of_removed_tab();
                    window.invalidate();
                    self.update_title_post_status();
                }
                MuxNotification::TabOrderChanged { .. } => {}
                MuxNotification::ParkedTabsChanged { .. } => {
                    window.invalidate();
                    self.update_title_post_status();
                }
                MuxNotification::AgentMetadataChanged { .. } => {
                    window.invalidate();
                    self.update_title_post_status();
                }
                MuxNotification::WindowRemoved(_window_id) => {
                    // Handled by frontend
                }
                MuxNotification::AssignClipboard { .. } => {
                    // Handled by frontend
                }
                MuxNotification::SaveToDownloads { .. } => {
                    // Handled by frontend
                }
                MuxNotification::PaneFocused(pane_id) => {
                    log::debug!("termwindow handling PaneFocused pane_id={pane_id}");
                    // Also handled by clientpane
                    self.update_title_post_status();
                }
                MuxNotification::TabResized { tab_id, .. } => {
                    log::debug!("termwindow handling TabResized tab_id={tab_id}");
                    // Resize/topology changes need a full repaint so that
                    // pane backgrounds and glyphs don't linger in regions
                    // that now belong to a different pane.
                    window.invalidate();
                    self.update_title_post_status();
                }
                MuxNotification::TabTitleChanged { tab_id, ref title } => {
                    log::debug!(
                        "termwindow handling TabTitleChanged tab_id={tab_id} title={title:?}"
                    );
                    self.update_title_post_status();
                }
                MuxNotification::PaneAdded(_)
                | MuxNotification::WorkspaceRenamed { .. }
                | MuxNotification::PaneRemoved(_)
                | MuxNotification::WindowWorkspaceChanged(_)
                | MuxNotification::ActiveWorkspaceChanged(_)
                | MuxNotification::Empty
                | MuxNotification::WindowCreated(_) => {}
            },
            TermWindowNotif::EmitStatusUpdate => {
                self.emit_status_event();
            }
            TermWindowNotif::GetSelectionForPane { pane_id, tx } => {
                let mux = Mux::get();
                let pane = mux
                    .get_pane(pane_id)
                    .ok_or_else(|| anyhow!("pane id {} is not valid", pane_id))?;

                tx.try_send(self.selection_text(&pane))
                    .map_err(chan_err)
                    .context("send GetSelectionForPane response")?;
            }
            TermWindowNotif::Apply(func) => {
                func(self);
            }
            TermWindowNotif::SwitchToMuxWindow(mux_window_id) => {
                self.mux_window_id = mux_window_id;
                *self.mux_window_id_for_subscriptions.lock().unwrap() = mux_window_id;

                self.clear_all_overlays();
                self.current_highlight.take();
                self.invalidate_fancy_tab_bar();
                self.invalidate_modal();

                self.resize_shown_tab();
                self.update_title();
                window.invalidate();
            }
            TermWindowNotif::SetInnerSize { width, height } => {
                self.set_inner_size(window, width, height);
            }
        }
        if let Some(check) = reply_check {
            self.acknowledge_visible_agent_attention(check);
        }

        Ok(())
    }

    fn set_inner_size(&mut self, window: &Window, width: usize, height: usize) {
        self.resizes_pending += 1;
        window.set_inner_size(width, height);
    }

    /// Take care to remove our panes from the mux, otherwise
    /// we can leave the mux with no windows but some panes
    /// and it won't believe that we are empty.
    fn clear_all_overlays(&mut self) {
        let overlay_panes_to_cancel = self
            .pane_state
            .borrow()
            .iter()
            .filter_map(|(_, state)| state.overlay.as_ref().map(|overlay| overlay.pane.pane_id()))
            .collect::<Vec<_>>();

        for pane_id in overlay_panes_to_cancel {
            self.cancel_overlay_for_pane(pane_id);
        }

        let tab_overlays_to_cancel = self
            .tab_state
            .borrow()
            .iter()
            .filter_map(|(tab_id, state)| state.overlay.as_ref().map(|_| *tab_id))
            .collect::<Vec<_>>();

        for tab_id in tab_overlays_to_cancel {
            self.cancel_overlay_for_tab(tab_id, None);
        }

        self.pane_state.borrow_mut().clear();
        self.tab_state.borrow_mut().clear();
    }

    fn apply_icon(window: &Window) -> anyhow::Result<()> {
        let image = image::load_from_memory(ICON_DATA)?.into_rgba8();
        let (width, height) = image.dimensions();
        window.set_icon(Image::with_rgba32(
            width as usize,
            height as usize,
            width as usize * 4,
            image.as_raw(),
        ));
        Ok(())
    }

    fn schedule_status_update(&self) {
        if let Some(window) = self.window.as_ref() {
            window.notify(TermWindowNotif::EmitStatusUpdate);
        }
    }

    fn is_pane_visible(&mut self, pane_id: PaneId) -> bool {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return false,
        };

        let tab_id = tab.tab_id();
        if let Some(tab_overlay) = self
            .tab_state(tab_id)
            .overlay
            .as_ref()
            .map(|overlay| overlay.pane.clone())
        {
            return tab_overlay.pane_id() == pane_id;
        }

        tab.contains_pane(pane_id)
    }

    fn mux_pane_output_event(&mut self, pane_id: PaneId) {
        metrics::histogram!("mux.pane_output_event.rate").record(1.);
        if self.is_pane_visible(pane_id) {
            if let Some(ref win) = self.window {
                win.invalidate();
            }
        }
    }

    fn acknowledge_visible_agent_attention(&mut self, check: ShownReplyCheck) {
        if self.focused.is_none() {
            return;
        }
        let Some(tab) = self.get_active_mux_tab() else {
            return;
        };
        if !check.covers(tab.tab_id()) {
            return;
        }
        let Some(pane) = self.get_active_pane_no_overlay() else {
            return;
        };
        if self
            .get_active_pane_or_overlay()
            .is_none_or(|visible| visible.pane_id() != pane.pane_id())
        {
            return;
        }
        let client_pane = pane.downcast_ref::<wakterm_client::pane::ClientPane>();
        let shown = ShownAgentPane {
            tab_id: tab.tab_id(),
            pane_id: pane.pane_id(),
            mirrored: client_pane.is_some(),
        };
        if Mux::get().acknowledge_shown_agent_reply(shown) {
            if let Some(client_pane) = client_pane {
                client_pane.acknowledge_agent_attention();
            }
        }
    }

    fn mux_pane_output_event_callback(
        n: MuxNotification,
        window: &Window,
        mux_window_id: MuxWindowId,
        dead: &Arc<AtomicBool>,
    ) -> bool {
        if dead.load(Ordering::Relaxed) {
            // Subscription cancelled asynchronously
            return false;
        }

        match n {
            MuxNotification::Alert {
                pane_id,
                alert:
                    Alert::OutputSinceFocusLost
                    | Alert::CurrentWorkingDirectoryChanged
                    | Alert::WindowTitleChanged(_)
                    | Alert::TabTitleChanged(_)
                    | Alert::IconTitleChanged(_)
                    | Alert::Progress(_)
                    | Alert::SetUserVar { .. }
                    | Alert::Bell,
            }
            | MuxNotification::PaneFocused(pane_id)
            | MuxNotification::PaneRemoved(pane_id)
            | MuxNotification::PaneOutput(pane_id) => {
                // Check window validity and propagate to the window event handler
                // that will do the full pane visibility check.
                let mux = Mux::get();
                if mux.get_window(mux_window_id).is_none() {
                    // If the window is not found, the mux_window_id may be stale during
                    // a workspace switch - skip this notif but keep the subscription.
                    // (next notifs should finish the workspace switch & reconcile the state)
                    return true;
                }
                let _ = pane_id;
            }
            MuxNotification::PaneAdded(_pane_id) => {
                // If some other client spawns a pane inside this window, this
                // gives us an opportunity to attach it to the clipboard.
                let mux = Mux::get();
                return mux.get_window(mux_window_id).is_some();
            }
            MuxNotification::AgentMetadataChanged { pane_id, .. } => {
                let mux = Mux::get();
                if mux
                    .resolve_pane_id(pane_id)
                    .is_none_or(|(_, window_id, _)| window_id != mux_window_id)
                {
                    return true;
                }
            }
            MuxNotification::TabAddedToWindow { window_id, .. }
            | MuxNotification::TabOrderChanged { window_id, .. }
            | MuxNotification::ParkedTabsChanged { window_id, .. }
            | MuxNotification::WindowTitleChanged { window_id, .. }
            | MuxNotification::WindowInvalidated(window_id) => {
                if window_id != mux_window_id {
                    return true;
                }
            }
            MuxNotification::WindowRemoved(window_id) => {
                if window_id != mux_window_id {
                    return true;
                }
                // The removed window matches our current mux_window_id.
                // During workspace switches, mux_window_id may be stale.
                // Skip this notification but keep the subscription alive.
                // (next notifs should finish the workspace switch & reconcile the state)
                return true;
            }
            MuxNotification::TabResized { tab_id, .. }
            | MuxNotification::TabTitleChanged { tab_id, .. } => {
                let mux = Mux::get();
                if mux.window_containing_tab(tab_id) == Some(mux_window_id) {
                    // fall through
                } else {
                    return true;
                }
            }
            MuxNotification::Alert {
                alert: Alert::ToastNotification { .. },
                ..
            }
            | MuxNotification::AssignClipboard { .. }
            | MuxNotification::SaveToDownloads { .. }
            | MuxNotification::WindowCreated(_)
            | MuxNotification::ActiveWorkspaceChanged(_)
            | MuxNotification::WorkspaceRenamed { .. }
            | MuxNotification::Empty
            | MuxNotification::WindowWorkspaceChanged(_) => return true,
            MuxNotification::Alert {
                alert: Alert::PaletteChanged { .. },
                ..
            } => {
                // fall through
            }
        }

        window.notify(TermWindowNotif::MuxNotification(n));

        true
    }

    fn subscribe_to_pane_updates(&self) {
        let window = self.window.clone().expect("window to be valid on startup");
        let mux_window_id = Arc::clone(&self.mux_window_id_for_subscriptions);
        let mux = Mux::get();
        let dead = Arc::clone(&self.mux_subscription_dead);
        mux.subscribe(move |n| {
            if dead.load(Ordering::Relaxed) {
                // Unsubscribe this handler from the mux
                return false;
            }
            let mux_window_id = *mux_window_id.lock().unwrap();
            let window = window.clone();
            let dead = dead.clone();
            promise::spawn::spawn_into_main_thread(async move {
                Self::mux_pane_output_event_callback(n, &window, mux_window_id, &dead)
            })
            .detach();
            true
        });
    }

    fn emit_status_event(&mut self) {
        self.emit_window_event("update-right-status", None);
        self.emit_window_event("update-status", None);
    }

    fn schedule_window_event(&mut self, name: &str, pane_id: Option<PaneId>) {
        let window = GuiWin::new(self);
        let pane = match pane_id {
            Some(pane_id) => Mux::get().get_pane(pane_id),
            None => None,
        };
        let pane = match pane {
            Some(pane) => pane,
            None => match self.get_active_pane_or_overlay() {
                Some(pane) => pane,
                None => return,
            },
        };
        let pane = MuxPane(pane.pane_id());
        let name = name.to_string();

        async fn do_event(
            lua: Option<Rc<mlua::Lua>>,
            name: String,
            window: GuiWin,
            pane: MuxPane,
        ) -> anyhow::Result<()> {
            let again = if let Some(lua) = lua {
                let args = lua.pack_multi((window.clone(), pane))?;

                if let Err(err) = config::lua::emit_event(&lua, (name.clone(), args)).await {
                    log::error!("while processing {} event: {:#}", name, err);
                }
                true
            } else {
                false
            };

            window
                .window
                .notify(TermWindowNotif::FinishWindowEvent { name, again });

            Ok(())
        }

        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            do_event(lua, name, window, pane)
        }))
        .detach();
    }

    /// Called as part of finishing up a callout to lua.
    /// If again==false it means that there isn't a lua config
    /// to execute against, so we should just mark as done.
    /// Otherwise, if there is a queued item, schedule it now.
    fn finish_window_event(&mut self, name: &str, again: bool) {
        let state = self
            .event_states
            .entry(name.to_string())
            .or_insert(EventState::None);
        if again {
            match state {
                EventState::InProgress => {
                    *state = EventState::None;
                }
                EventState::InProgressWithQueued(pane) => {
                    let pane = *pane;
                    *state = EventState::InProgress;
                    self.schedule_window_event(name, pane);
                }
                EventState::None => {}
            }
        } else {
            *state = EventState::None;
        }
    }

    pub fn emit_window_event(&mut self, name: &str, pane_id: Option<PaneId>) {
        if self.get_active_pane_or_overlay().is_none() || self.window.is_none() {
            return;
        }

        let state = self
            .event_states
            .entry(name.to_string())
            .or_insert(EventState::None);
        match state {
            EventState::InProgress => {
                // Flag that we want to run again when the currently
                // executing event calls finish_window_event().
                *state = EventState::InProgressWithQueued(pane_id);
                return;
            }
            EventState::InProgressWithQueued(other_pane) => {
                // We've already got one copy executing and another
                // pending dispatch, so don't queue another.
                if pane_id != *other_pane {
                    log::warn!(
                        "Cannot queue {} event for pane {:?}, as \
                         there is already an event queued for pane {:?} \
                         in the same window",
                        name,
                        pane_id,
                        other_pane
                    );
                }
                return;
            }
            EventState::None => {
                // Nothing pending, so schedule a call now
                *state = EventState::InProgress;
                self.schedule_window_event(name, pane_id);
            }
        }
    }

    fn check_for_dirty_lines_and_invalidate_selection(&mut self, pane: &Arc<dyn Pane>) {
        let dims = pane.get_dimensions();
        let viewport = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top);
        let visible_range = viewport..viewport + dims.viewport_rows as StableRowIndex;
        let seqno = self.selection(pane.pane_id()).seqno;
        let dirty = pane.get_changed_since(visible_range, seqno);

        if dirty.is_empty() {
            return;
        }
        if pane.downcast_ref::<CopyOverlay>().is_none()
            && pane.downcast_ref::<QuickSelectOverlay>().is_none()
        {
            // If any of the changed lines intersect with the
            // selection, then we need to clear the selection, but not
            // when the search overlay is active; the search overlay
            // marks lines as dirty to force invalidate them for
            // highlighting purpose but also manipulates the selection
            // and we want to allow it to retain the selection it made!

            let clear_selection =
                if let Some(selection_range) = self.selection(pane.pane_id()).range.as_ref() {
                    let selection_rows = selection_range.rows();
                    selection_rows.into_iter().any(|row| dirty.contains(row))
                } else {
                    false
                };

            if clear_selection {
                self.selection(pane.pane_id()).range.take();
                self.selection(pane.pane_id()).origin.take();
                self.selection(pane.pane_id()).seqno = pane.get_current_seqno();
            }
        }
    }
}

impl TermWindow {
    fn toggle_tab_bar_position(&mut self) -> anyhow::Result<()> {
        let at_bottom = !self.config.tab_bar_at_bottom;
        self.config_overrides = tab_bar_position_override(
            &self.config_overrides,
            at_bottom,
            configuration().tab_bar_at_bottom,
        )?;
        self.config_was_reloaded();
        Ok(())
    }

    fn toggle_tab_activity_order(&mut self) {
        self.tab_activity_order = !self.tab_activity_order;
        self.update_title();
    }

    fn toggle_unpark_on_turn_end(&mut self) {
        self.unpark_on_turn_end = !self.unpark_on_turn_end;
        // Only turns completed from now on bring a tab back.
        self.parked_turn_baselines.clear();
        self.update_title();
        wakterm_toast_notification::show(wakterm_toast_notification::ToastNotification {
            title: if self.unpark_on_turn_end {
                "Parked tabs return when a turn ends"
            } else {
                "Parked tabs stay parked"
            }
            .to_string(),
            message: if self.unpark_on_turn_end {
                "A parked tab is unparked in this window when one of its agents completes a turn."
            } else {
                "Parked tabs no longer unpark when their agents complete a turn."
            }
            .to_string(),
            url: None,
            timeout: Some(Duration::from_secs(4)),
        });
    }

    /// Unparks the parked tabs whose agents completed a turn since they
    /// were first seen parked, when this window does that.
    fn unpark_tabs_whose_turn_ended(&mut self) {
        if !self.unpark_on_turn_end {
            return;
        }
        let mux = Mux::get();
        let Some(parked) = mux
            .get_window(self.mux_window_id)
            .map(|window| window.parked_tab_ids())
        else {
            return;
        };
        let last_turns = mux.last_turn_completed_at_by_tab(self.mux_window_id);
        for tab_id in tabs_whose_turn_ended(
            &mut self.parked_turn_baselines,
            &parked,
            &last_turns,
            chrono::Utc::now(),
        ) {
            if let Err(err) = mux.set_tab_parked(self.mux_window_id, tab_id, false) {
                log::warn!("unparking tab {tab_id} after its agent's turn ended: {err:#}");
            }
        }
    }

    /// In activity order, when the active tab has left the tab bar, closed
    /// or parked, activates the tab next to it in the order the tab bar
    /// showed, the following one or, for the last tab, the one before. The
    /// mux picks a replacement by the window's own tab order, which activity
    /// order does not show.
    fn activate_activity_order_neighbor_of_removed_tab(&mut self) {
        if !self.tab_activity_order {
            return;
        }
        let Some(removed) = self.displayed_active_tab else {
            return;
        };
        let current = self.display_tab_ids();
        if current.contains(&removed) {
            return;
        }
        let shown = std::mem::take(&mut self.displayed_tab_ids);
        self.displayed_active_tab = None;
        let Some(neighbor) = activity_order_neighbor(&shown, removed, &current) else {
            return;
        };
        if let Some(idx) = current.iter().position(|tab_id| *tab_id == neighbor) {
            if let Err(err) = self.activate_tab(idx as isize) {
                log::warn!("activating the removed tab's neighbor: {err:#}");
            }
        }
    }

    /// Visible tabs in tab bar order. Tab indices in key assignments and the
    /// tab bar refer to positions in this list.
    fn display_tab_ids(&self) -> Vec<TabId> {
        let mux = Mux::get();
        if self.tab_activity_order {
            return mux.visible_tab_ids_by_activity(self.mux_window_id);
        }
        mux.get_window(self.mux_window_id)
            .map(|window| window.iter_visible().map(|tab| tab.tab_id()).collect())
            .unwrap_or_default()
    }

    fn palette(&mut self) -> &ColorPalette {
        if self.palette.is_none() {
            self.palette
                .replace(config::TermConfig::new().color_palette());
        }
        self.palette.as_ref().unwrap()
    }

    pub fn config_was_reloaded(&mut self) {
        log::debug!(
            "config was reloaded, overrides: {:?}",
            self.config_overrides
        );
        self.key_table_state.clear_stack();
        self.connection_name = Connection::get().unwrap().name();
        let config = match config::overridden_config(&self.config_overrides) {
            Ok(config) => config,
            Err(err) => {
                log::error!(
                    "Failed to apply config overrides to window: {:#}: {:?}",
                    err,
                    self.config_overrides
                );
                configuration()
            }
        };
        self.config = config.clone();
        self.palette.take();

        let mux = Mux::get();
        let window = match mux.get_window(self.mux_window_id) {
            Some(window) => window,
            _ => return,
        };
        if window.visible_len() == 1 {
            self.show_tab_bar = config.enable_tab_bar && !config.hide_tab_bar_if_only_one_tab;
        } else {
            self.show_tab_bar = config.enable_tab_bar;
        }
        *self.cursor_blink_state.borrow_mut() = ColorEase::new(
            config.cursor_blink_rate,
            config.cursor_blink_ease_in,
            config.cursor_blink_rate,
            config.cursor_blink_ease_out,
            None,
        );
        *self.blink_state.borrow_mut() = ColorEase::new(
            config.text_blink_rate,
            config.text_blink_ease_in,
            config.text_blink_rate,
            config.text_blink_ease_out,
            None,
        );
        *self.rapid_blink_state.borrow_mut() = ColorEase::new(
            config.text_blink_rate_rapid,
            config.text_blink_rapid_ease_in,
            config.text_blink_rate_rapid,
            config.text_blink_rapid_ease_out,
            None,
        );

        self.show_scroll_bar = config.enable_scroll_bar;
        self.shape_generation += 1;
        {
            let mut shape_cache = self.shape_cache.borrow_mut();
            shape_cache.update_config(&config);
            shape_cache.clear();
        }
        self.line_state_cache.borrow_mut().update_config(&config);
        self.line_quad_cache.borrow_mut().update_config(&config);
        self.line_to_ele_shape_cache
            .borrow_mut()
            .update_config(&config);
        self.fancy_tab_bar.take();
        self.invalidate_fancy_tab_bar();
        self.invalidate_modal();
        self.input_map = InputMap::new(&config);
        self.leader_is_down = None;
        self.render_state.as_mut().map(|rs| rs.config_changed());
        let dimensions = self.dimensions;

        if let Err(err) = self.fonts.config_changed(&config) {
            log::error!("Failed to load font configuration: {:#}", err);
        }

        if let Some(window) = mux.get_window(self.mux_window_id) {
            let term_config: Arc<dyn TerminalConfiguration> =
                Arc::new(TermConfig::with_config(config.clone()));
            for tab in window.iter() {
                for pane in tab.iter_panes_ignoring_zoom() {
                    pane.pane.set_config(Arc::clone(&term_config));
                }
            }
            for state in self.pane_state.borrow().values() {
                if let Some(overlay) = &state.overlay {
                    overlay.pane.set_config(Arc::clone(&term_config));
                }
            }
            for state in self.tab_state.borrow().values() {
                if let Some(overlay) = &state.overlay {
                    overlay.pane.set_config(Arc::clone(&term_config));
                }
            }
        }

        if let Some(window) = self.window.as_ref().map(|w| w.clone()) {
            self.load_os_parameters();
            self.apply_scale_change(&dimensions, self.fonts.get_font_scale());
            self.apply_dimensions(&dimensions, None, &window);
            window.config_did_change(&config);
            window.invalidate();
        }

        // Do this after we've potentially adjusted scaling based on config/padding
        // and window size
        self.window_background = reload_background_image(
            &config,
            &self.window_background,
            &self.dimensions,
            &self.render_metrics,
        );

        self.invalidate_modal();
        self.emit_window_event("window-config-reloaded", None);
    }

    fn invalidate_modal(&mut self) {
        if let Some(modal) = self.get_modal() {
            modal.reconfigure(self);
            if let Some(window) = self.window.as_ref() {
                window.invalidate();
            }
        }
    }

    pub fn cancel_modal(&self) {
        self.modal.borrow_mut().take();
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    pub fn set_modal(&self, modal: Rc<dyn Modal>) {
        self.modal.borrow_mut().replace(modal);
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    fn get_modal(&self) -> Option<Rc<dyn Modal>> {
        self.modal.borrow().as_ref().map(|m| Rc::clone(&m))
    }

    fn update_scrollbar(&mut self) {
        if !self.show_scroll_bar {
            return;
        }

        let tab = match self.get_active_pane_or_overlay() {
            Some(tab) => tab,
            None => return,
        };

        let render_dims = tab.get_dimensions();
        if render_dims == self.last_scroll_info {
            return;
        }

        self.last_scroll_info = render_dims;

        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    /// Called by various bits of code to update the title bar.
    /// Let's also trigger the status event so that it can choose
    /// to update the right-status.
    fn update_title(&mut self) {
        self.schedule_status_update();
        self.schedule_title_update();
    }

    /// Queues one rebuild of the tab bar and window title behind the events
    /// already waiting. Every request made before it runs is served by it:
    /// a rebuild formats every tab, and title and agent changes in a window
    /// of many tabs can arrive faster than rebuilds made one per change.
    fn schedule_title_update(&mut self) {
        if self.title_update_scheduled {
            return;
        }
        let Some(window) = self.window.clone() else {
            self.update_title_impl();
            return;
        };
        self.title_update_scheduled = true;
        window.notify(TermWindowNotif::Apply(Box::new(|term_window| {
            term_window.title_update_scheduled = false;
            term_window.update_title_impl();
        })));
    }

    fn window_contains_pane(&mut self, pane_id: PaneId) -> bool {
        let mux = Mux::get();

        let (_domain, window_id, _tab_id) = match mux.resolve_pane_id(pane_id) {
            Some(tuple) => tuple,
            None => return false,
        };

        return window_id == self.mux_window_id;
    }

    fn emit_user_var_event(&mut self, pane_id: PaneId, name: String, value: String) {
        if !self.window_contains_pane(pane_id) {
            return;
        }

        let mux = Mux::get();
        let window = GuiWin::new(self);
        let pane = match mux.get_pane(pane_id) {
            Some(pane) => mux_lua::MuxPane(pane.pane_id()),
            None => return,
        };

        async fn do_event(
            lua: Option<Rc<mlua::Lua>>,
            name: String,
            value: String,
            window: GuiWin,
            pane: MuxPane,
        ) -> anyhow::Result<()> {
            if let Some(lua) = lua {
                let args = lua.pack_multi((window.clone(), pane, name, value))?;
                if let Err(err) =
                    config::lua::emit_event(&lua, ("user-var-changed".to_string(), args)).await
                {
                    log::error!("while processing user-var-changed event: {:#}", err);
                }
            }

            window
                .window
                .notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                    term_window.update_title();
                })));

            Ok(())
        }

        promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
            do_event(lua, name, value, window, pane)
        }))
        .detach();
    }

    /// Called by window:set_right_status after the status has
    /// been updated; let's update the bar
    pub fn update_title_post_status(&mut self) {
        self.schedule_title_update();
    }

    fn update_title_impl(&mut self) {
        let mux = Mux::get();
        // Do not retain this read guard while gathering tab and pane information;
        // those helpers may acquire the window lock again.
        if mux.get_window(self.mux_window_id).is_none() {
            return;
        }
        // A title update can run after the active tab closed or was parked
        // and before the window hears of it. The order it last showed decides
        // that tab's successor, so that is settled before the order is
        // replaced.
        self.activate_activity_order_neighbor_of_removed_tab();
        self.unpark_tabs_whose_turn_ended();
        let tabs = self.get_tab_information();
        let panes = self.get_pane_information();
        let active_tab = tabs.iter().find(|t| t.is_active).cloned();
        self.displayed_tab_ids = tabs.iter().map(|tab| tab.tab_id).collect();
        self.displayed_active_tab = active_tab.as_ref().map(|tab| tab.tab_id);
        let active_pane = panes.iter().find(|p| p.is_active).cloned();

        let border = self.get_os_border();
        let tab_bar_height = self.tab_bar_pixel_height().unwrap_or(0.);
        let tab_bar_y = if self.config.tab_bar_at_bottom {
            ((self.dimensions.pixel_height as f32) - (tab_bar_height + border.bottom.get() as f32))
                .max(0.)
        } else {
            border.top.get() as f32
        };

        let tab_bar_height = self.tab_bar_pixel_height().unwrap_or(0.);

        let hovering_in_tab_bar = match &self.current_mouse_event {
            Some(event) => {
                let mouse_y = event.coords.y as f32;
                mouse_y >= tab_bar_y as f32 && mouse_y < tab_bar_y as f32 + tab_bar_height
            }
            None => false,
        };

        let new_tab_bar = TabBarState::new(
            self.dimensions.pixel_width / self.render_metrics.cell_size.width as usize,
            if hovering_in_tab_bar {
                Some(self.last_mouse_coords.0)
            } else {
                None
            },
            &tabs,
            &panes,
            self.config.resolved_palette.tab_bar.as_ref(),
            &self.config,
            &self.left_status,
            &self.right_status,
        );
        if new_tab_bar != self.tab_bar {
            self.tab_bar = new_tab_bar;
            self.invalidate_fancy_tab_bar();
            self.invalidate_modal();
            if let Some(window) = self.window.as_ref() {
                window.invalidate();
            }
        }

        let num_tabs = tabs.len();
        if num_tabs == 0 {
            return;
        }

        let title = match config::run_immediate_with_lua_config(|lua| {
            if let Some(lua) = lua.filter(|lua| {
                config::lua::has_event_handler(lua, "format-window-title").unwrap_or(true)
            }) {
                let tabs = lua.create_sequence_from(tabs.clone().into_iter())?;
                let panes = lua.create_sequence_from(panes.clone().into_iter())?;

                let v = config::lua::emit_sync_callback(
                    &*lua,
                    (
                        "format-window-title".to_string(),
                        (
                            active_tab.clone(),
                            active_pane.clone(),
                            tabs,
                            panes,
                            (*self.config).clone(),
                        ),
                    ),
                )?;
                match &v {
                    mlua::Value::Nil => Ok(None),
                    _ => Ok(Some(String::from_lua(v, &*lua)?)),
                }
            } else {
                Ok(None)
            }
        }) {
            Ok(s) => s,
            Err(err) => {
                log::warn!("format-window-title: {}", err);
                None
            }
        };

        let title = match title {
            Some(title) => title,
            None => default_window_title(active_tab.as_ref(), active_pane.as_ref(), num_tabs),
        };

        if let Some(window) = self.window.as_ref() {
            window.set_title(&title);

            let show_tab_bar = if num_tabs == 1 {
                self.config.enable_tab_bar && !self.config.hide_tab_bar_if_only_one_tab
            } else {
                self.config.enable_tab_bar
            };

            // If the number of tabs changed and caused the tab bar to
            // hide/show, then we'll need to resize things.  It is simplest
            // to piggy back on the config reloading code for that, so that
            // is what we're doing.
            if show_tab_bar != self.show_tab_bar {
                self.config_was_reloaded();
            }
        }
        self.schedule_next_status_update();
    }

    fn schedule_next_status_update(&mut self) {
        if let Some(window) = self.window.as_ref() {
            let now = Instant::now();
            if self.last_status_call <= now {
                let interval = Duration::from_millis(self.config.status_update_interval);
                let target = now + interval;
                self.last_status_call = target;

                let window = window.clone();
                promise::spawn::spawn(async move {
                    Timer::at(target).await;
                    window.notify(TermWindowNotif::EmitStatusUpdate);
                })
                .detach();
            }
        }
    }

    fn update_text_cursor(&mut self, pos: &PositionedPane) {
        if let Some(win) = self.window.as_ref() {
            let cursor = pos.pane.get_cursor_position();
            let top = pos.pane.get_dimensions().physical_top;
            let tab_bar_height = if self.show_tab_bar && !self.config.tab_bar_at_bottom {
                self.tab_bar_pixel_height().unwrap()
            } else {
                0.0
            };
            let (padding_left, padding_top) = self.padding_left_top();

            let r = Rect::new(
                Point::new(
                    (((cursor.x + pos.left) as isize).max(0) * self.render_metrics.cell_size.width)
                        .add(padding_left as isize),
                    ((cursor.y + pos.top as isize - top).max(0)
                        * self.render_metrics.cell_size.height)
                        .add(tab_bar_height as isize)
                        .add(padding_top as isize),
                ),
                self.render_metrics.cell_size,
            );
            win.set_text_cursor_position(r);
        }
    }

    fn activate_window(&mut self, window_idx: usize) -> anyhow::Result<()> {
        let windows = front_end().gui_windows();
        if let Some(win) = windows.get(window_idx) {
            win.window.focus();
        }
        Ok(())
    }

    fn activate_window_relative(&mut self, delta: isize, wrap: bool) -> anyhow::Result<()> {
        let windows = front_end().gui_windows();
        let my_idx = windows
            .iter()
            .position(|w| Some(&w.window) == self.window.as_ref())
            .ok_or_else(|| anyhow!("I'm not in the window list!?"))?;

        let idx = my_idx as isize + delta;

        let idx = if wrap {
            let idx = if idx < 0 {
                windows.len() as isize + idx
            } else {
                idx
            };
            idx as usize % windows.len()
        } else {
            if idx < 0 {
                0
            } else if idx >= windows.len() as isize {
                windows.len().saturating_sub(1)
            } else {
                idx as usize
            }
        };

        if let Some(win) = windows.get(idx) {
            win.window.focus();
        }

        Ok(())
    }

    fn activate_tab(&mut self, tab_idx: isize) -> anyhow::Result<()> {
        let mux = Mux::get();
        let tab_ids = self.display_tab_ids();

        // This logic is coupled with the CliSubCommand::ActivateTab
        // logic in wakterm/src/main.rs. If you update this, update that!
        let max = tab_ids.len();

        let tab_idx = if tab_idx < 0 {
            max.saturating_sub(tab_idx.abs() as usize)
        } else {
            tab_idx as usize
        };

        if tab_idx < max {
            let tab_id = tab_ids[tab_idx];
            let started = std::env::var_os("WAKTERM_TRACE_TAB_LATENCY")
                .is_some()
                .then(Instant::now);
            mux.set_active_tab_for_current_identity(self.mux_window_id, tab_id)?;
            if let Some(started) = started {
                log::info!(
                    "tab_latency action=activate-tab window_id={} tab_idx={} tab_id={} mux_ms={:.1}",
                    self.mux_window_id,
                    tab_idx,
                    tab_id,
                    started.elapsed().as_secs_f64() * 1000.0
                );
                self.pending_tab_switch_paint_trace = Some((Instant::now(), tab_id, tab_idx));
            }

            if let Some(tab) = self.get_active_pane_or_overlay() {
                tab.focus_changed(true);
            }

            self.update_title();
            self.update_scrollbar();
        }
        Ok(())
    }

    fn activate_tab_relative(&mut self, delta: isize, wrap: bool) -> anyhow::Result<()> {
        let max = self.display_tab_ids().len();
        ensure!(max > 0, "no more tabs");

        // This logic is coupled with the CliSubCommand::ActivateTab
        // logic in wakterm/src/main.rs. If you update this, update that!
        let active = self
            .get_active_tab_index()
            .ok_or_else(|| anyhow!("window has no active tab for this client"))?
            as isize;
        let tab = active + delta;
        let tab = if wrap {
            let tab = if tab < 0 { max as isize + tab } else { tab };
            (tab as usize % max) as isize
        } else {
            if tab < 0 {
                0
            } else if tab >= max as isize {
                max as isize - 1
            } else {
                tab
            }
        };
        self.activate_tab(tab)
    }

    fn activate_last_tab(&mut self) -> anyhow::Result<()> {
        match self.get_last_active_tab_index() {
            Some(idx) => self.activate_tab(idx as isize),
            None => Ok(()),
        }
    }

    fn move_tab(&mut self, tab_idx: usize) -> anyhow::Result<()> {
        ensure!(
            !self.tab_activity_order,
            "tabs cannot be moved while they are ordered by activity"
        );
        let mux = Mux::get();
        let active = self
            .get_active_tab_index()
            .ok_or_else(|| anyhow!("window has no active tab for this client"))?;
        let mut window = mux
            .get_window_mut(self.mux_window_id)
            .ok_or_else(|| anyhow!("no such window"))?;

        let max = window.visible_len();
        ensure!(max > 0, "no more tabs");

        ensure!(tab_idx < max, "cannot move a tab out of range");

        let moved_tab_id = window.move_visible_by_idx(active, tab_idx)?.tab_id();
        let tab_ids = window.iter().map(|tab| tab.tab_id()).collect();

        drop(window);
        mux.set_active_tab_for_current_identity(self.mux_window_id, moved_tab_id)?;
        mux.notify_tab_order_changed(self.mux_window_id, tab_ids);
        self.update_title();
        self.update_scrollbar();

        Ok(())
    }

    fn show_input_selector(&mut self, args: &config::keyassignment::InputSelector) {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        // Ignore any current overlay: we're going to cancel it out below
        // and we don't want this new one to reference that cancelled pane
        let pane = match self.get_active_pane_no_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let args = args.clone();

        let gui_win = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());

        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::selector::selector(term, args, gui_win, pane)
        });
        self.assign_overlay(tab.tab_id(), overlay);
        promise::spawn::spawn(future).detach();
    }

    fn show_prompt_input_line(&mut self, args: &PromptInputLine) {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let args = args.clone();

        let gui_win = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());

        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::prompt::show_line_prompt_overlay(term, args, gui_win, pane)
        });
        self.assign_overlay(tab.tab_id(), overlay);
        promise::spawn::spawn(future).detach();
    }

    fn show_prompt_rename_tab(&mut self) {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        let description = "Enter new name for tab".to_string();
        let prompt = "> ".to_string();
        let tab_id = tab.tab_id();
        let initial_value = tab.get_explicit_title();

        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::prompt::show_rename_tab_prompt_overlay(
                term,
                description,
                prompt,
                initial_value,
                tab_id,
            )
        });
        self.assign_overlay(tab_id, overlay);
        promise::spawn::spawn(future).detach();
    }

    fn show_confirmation(&mut self, args: &Confirmation) {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let args = args.clone();

        let gui_win = GuiWin::new(self);
        let pane = MuxPane(pane.pane_id());

        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::confirm::show_confirmation_overlay(term, args, gui_win, pane)
        });
        self.assign_overlay(tab.tab_id(), overlay);
        promise::spawn::spawn(future).detach();
    }

    fn show_debug_overlay(&mut self) {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        let gui_win = GuiWin::new(self);

        let opengl_info = self.opengl_info.as_deref().unwrap_or("Unknown").to_string();
        let connection_info = self.connection_name.clone();

        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::show_debug_overlay(term, gui_win, opengl_info, connection_info)
        });
        self.assign_overlay(tab.tab_id(), overlay);
        promise::spawn::spawn(future).detach();
    }

    fn show_tab_navigator(&mut self) {
        let Some(tab) = self.get_active_mux_tab() else {
            return;
        };
        let tab_id = tab.tab_id();
        let args = match crate::overlay::TabNavigatorArgs::new(self.mux_window_id, tab_id) {
            Ok(args) => args,
            Err(err) => {
                log::error!("cannot open tab navigator: {err:#}");
                return;
            }
        };
        let (overlay, future) = start_overlay(self, &tab, move |_tab_id, term| {
            crate::overlay::tab_navigator(args, term)
        });
        self.assign_overlay(tab_id, overlay);
        promise::spawn::spawn(future).detach();
    }

    fn activate_tab_needing_attention(&mut self, end: mux::AttentionQueueEnd) {
        match Mux::get().activate_agent_needing_attention(self.mux_window_id, end) {
            Ok(Some((tab_id, pane_id))) => {
                if let Some(pane) = Mux::get().get_pane(pane_id) {
                    pane.focus_changed(true);
                }
                // The reply is shown now; marking it seen at once lets the
                // next press move on to the next one.
                self.acknowledge_visible_agent_attention(ShownReplyCheck::Tab(tab_id));
                self.update_title();
                self.update_scrollbar();
            }
            Ok(None) => {}
            Err(err) => log::warn!("cannot activate an unseen agent response: {err:#}"),
        }
    }

    fn show_launcher(&mut self) {
        let title = "Launcher".to_string();
        let args = LauncherActionArgs {
            title: Some(title),
            flags: LauncherFlags::LAUNCH_MENU_ITEMS
                | LauncherFlags::WORKSPACES
                | LauncherFlags::DOMAINS
                | LauncherFlags::KEY_ASSIGNMENTS
                | LauncherFlags::COMMANDS,
            help_text: None,
            fuzzy_help_text: None,
            alphabet: None,
        };
        self.show_launcher_impl(args, 0);
    }

    fn show_launcher_impl(&mut self, args: LauncherActionArgs, initial_choice_idx: usize) {
        let mux_window_id = self.mux_window_id;
        let window = self.window.as_ref().unwrap().clone();

        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };

        let pane = match self.get_active_pane_or_overlay() {
            Some(pane) => pane,
            None => return,
        };

        let domain_id_of_current_pane = self
            .get_active_pane_no_overlay()
            .expect("tab has no panes!")
            .domain_id();
        let pane_id = pane.pane_id();
        let tab_id = tab.tab_id();
        let tab_ids = self.display_tab_ids();
        let title = args.title.unwrap();
        let flags = args.flags;
        let help_text = args.help_text.unwrap_or(
            "Select an item and press Enter=launch  \
             Esc=cancel  /=filter"
                .to_string(),
        );
        let fuzzy_help_text = args
            .fuzzy_help_text
            .unwrap_or("Fuzzy matching: ".to_string());

        let config = &self.config;
        let alphabet = args.alphabet.unwrap_or(config.launcher_alphabet.clone());

        promise::spawn::spawn(async move {
            let args = LauncherArgs::new(
                &title,
                flags,
                mux_window_id,
                tab_ids,
                pane_id,
                domain_id_of_current_pane,
                &help_text,
                &fuzzy_help_text,
                &alphabet,
            )
            .await;

            let win = window.clone();
            win.notify(TermWindowNotif::Apply(Box::new(move |term_window| {
                let mux = Mux::get();
                if let Some(tab) = mux.get_tab(tab_id) {
                    let window = window.clone();
                    let (overlay, future) =
                        start_overlay(term_window, &tab, move |_tab_id, term| {
                            launcher(args, term, window, initial_choice_idx)
                        });

                    term_window.assign_overlay(tab_id, overlay);
                    promise::spawn::spawn(future).detach();
                }
            })));
        })
        .detach();
    }

    /// Returns the Prompt semantic zones
    fn get_semantic_prompt_zones(&mut self, pane: &Arc<dyn Pane>) -> &[StableRowIndex] {
        let cache = self
            .semantic_zones
            .entry(pane.pane_id())
            .or_insert_with(SemanticZoneCache::default);

        let seqno = pane.get_current_seqno();
        if cache.seqno != seqno {
            let zones = pane.get_semantic_zones().unwrap_or_else(|_| vec![]);
            let mut zones: Vec<StableRowIndex> = zones
                .into_iter()
                .filter_map(|zone| {
                    if zone.semantic_type == wakterm_term::SemanticType::Prompt {
                        Some(zone.start_y)
                    } else {
                        None
                    }
                })
                .collect();
            // dedup to avoid issues where both left and right prompts are
            // defined: we only care if there were 1+ prompts on a line,
            // not about how many prompts are on a line.
            // <https://github.com/wakamex/wakterm/issues/1121>
            zones.dedup();
            cache.zones = zones;
            cache.seqno = seqno;
        }
        &cache.zones
    }

    fn scroll_to_prompt(&mut self, amount: isize, pane: &Arc<dyn Pane>) -> anyhow::Result<()> {
        let dims = pane.get_dimensions();
        let position = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top);
        let zone = {
            let zones = self.get_semantic_prompt_zones(&pane);
            let idx = match zones.binary_search(&position) {
                Ok(idx) | Err(idx) => idx,
            };
            let idx = ((idx as isize) + amount).max(0) as usize;
            zones.get(idx).cloned()
        };
        if let Some(zone) = zone {
            self.set_viewport(pane.pane_id(), Some(zone), dims);
        }

        if let Some(win) = self.window.as_ref() {
            win.invalidate();
        }
        Ok(())
    }

    fn scroll_by_page(&mut self, amount: f64, pane: &Arc<dyn Pane>) -> anyhow::Result<()> {
        let dims = pane.get_dimensions();
        let position = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top) as f64
            + (amount * dims.viewport_rows as f64);
        self.set_viewport(pane.pane_id(), Some(position as isize), dims);
        if let Some(win) = self.window.as_ref() {
            win.invalidate();
        }
        Ok(())
    }

    fn scroll_by_current_event_wheel_delta(&mut self, pane: &Arc<dyn Pane>) -> anyhow::Result<()> {
        if let Some(event) = &self.current_mouse_event {
            let amount = match event.kind {
                MouseEventKind::VertWheel(amount) => -amount,
                _ => return Ok(()),
            };
            self.scroll_by_line(amount.into(), pane)?;
        }
        Ok(())
    }

    fn scroll_by_line(&mut self, amount: isize, pane: &Arc<dyn Pane>) -> anyhow::Result<()> {
        let dims = pane.get_dimensions();
        let position = self
            .get_viewport(pane.pane_id())
            .unwrap_or(dims.physical_top)
            .saturating_add(amount);
        self.set_viewport(pane.pane_id(), Some(position), dims);
        if let Some(win) = self.window.as_ref() {
            win.invalidate();
        }
        Ok(())
    }

    fn move_tab_relative(&mut self, delta: isize) -> anyhow::Result<()> {
        ensure!(
            !self.tab_activity_order,
            "tabs cannot be moved while they are ordered by activity"
        );
        let mux = Mux::get();
        let window = mux
            .get_window(self.mux_window_id)
            .ok_or_else(|| anyhow!("no such window"))?;

        let max = window.visible_len();
        ensure!(max > 0, "no more tabs");

        let active = self
            .get_active_tab_index()
            .ok_or_else(|| anyhow!("window has no active tab for this client"))?;
        let tab = active as isize + delta;
        let tab = if tab < 0 {
            0usize
        } else if tab >= max as isize {
            max - 1
        } else {
            tab as usize
        };

        drop(window);
        self.move_tab(tab)
    }

    pub fn perform_key_assignment(
        &mut self,
        pane: &Arc<dyn Pane>,
        assignment: &KeyAssignment,
    ) -> anyhow::Result<PerformAssignmentResult> {
        use KeyAssignment::*;

        if let Some(modal) = self.get_modal() {
            if modal.perform_assignment(assignment, self) {
                return Ok(PerformAssignmentResult::Handled);
            }
        }

        match pane.perform_assignment(assignment) {
            PerformAssignmentResult::Unhandled => {}
            result => return Ok(result),
        }

        let window = self.window.as_ref().map(|w| w.clone());

        match assignment {
            ActivateKeyTable {
                name,
                timeout_milliseconds,
                replace_current,
                one_shot,
                until_unknown,
                prevent_fallback,
            } => {
                anyhow::ensure!(
                    self.input_map.has_table(name),
                    "ActivateKeyTable: no key_table named {}",
                    name
                );
                self.key_table_state.activate(KeyTableArgs {
                    name,
                    timeout_milliseconds: *timeout_milliseconds,
                    replace_current: *replace_current,
                    one_shot: *one_shot,
                    until_unknown: *until_unknown,
                    prevent_fallback: *prevent_fallback,
                });
                self.update_title();
            }
            PopKeyTable => {
                self.key_table_state.pop();
                self.update_title();
            }
            ClearKeyTableStack => {
                self.key_table_state.clear_stack();
                self.update_title();
            }
            Multiple(actions) => {
                for a in actions {
                    self.perform_key_assignment(pane, a)?;
                }
            }
            SpawnTab(spawn_where) => {
                self.spawn_tab(spawn_where);
            }
            SpawnWindow => {
                self.spawn_command(&SpawnCommand::default(), SpawnWhere::NewWindow);
            }
            SpawnCommandInNewTab(spawn) => {
                self.spawn_command(spawn, SpawnWhere::NewTab);
            }
            SpawnCommandInNewWindow(spawn) => {
                self.spawn_command(spawn, SpawnWhere::NewWindow);
            }
            SplitHorizontal(spawn) => {
                log::trace!("SplitHorizontal {:?}", spawn);
                self.spawn_command(
                    spawn,
                    SpawnWhere::SplitPane(SplitRequest {
                        direction: SplitDirection::Horizontal,
                        target_is_second: true,
                        size: MuxSplitSize::Percent(50),
                        top_level: false,
                    }),
                );
            }
            SplitVertical(spawn) => {
                log::trace!("SplitVertical {:?}", spawn);
                self.spawn_command(
                    spawn,
                    SpawnWhere::SplitPane(SplitRequest {
                        direction: SplitDirection::Vertical,
                        target_is_second: true,
                        size: MuxSplitSize::Percent(50),
                        top_level: false,
                    }),
                );
            }
            ToggleFullScreen => {
                self.window.as_ref().unwrap().toggle_fullscreen();
            }
            ToggleTabBarPosition => {
                self.toggle_tab_bar_position()?;
            }
            ToggleTabActivityOrder => self.toggle_tab_activity_order(),
            ToggleUnparkOnTurnEnd => self.toggle_unpark_on_turn_end(),
            ToggleAlwaysOnTop => {
                let window = self.window.clone().unwrap();
                let current_level = self.window_state.as_window_level();

                match current_level {
                    WindowLevel::AlwaysOnTop => {
                        window.set_window_level(WindowLevel::Normal);
                    }
                    WindowLevel::AlwaysOnBottom | WindowLevel::Normal => {
                        window.set_window_level(WindowLevel::AlwaysOnTop);
                    }
                }
            }
            ToggleAlwaysOnBottom => {
                let window = self.window.clone().unwrap();
                let current_level = self.window_state.as_window_level();

                match current_level {
                    WindowLevel::AlwaysOnBottom => {
                        window.set_window_level(WindowLevel::Normal);
                    }
                    WindowLevel::AlwaysOnTop | WindowLevel::Normal => {
                        window.set_window_level(WindowLevel::AlwaysOnBottom);
                    }
                }
            }
            SetWindowLevel(level) => {
                let window = self.window.clone().unwrap();
                window.set_window_level(level.clone());
            }
            CopyTo(dest) => {
                let text = self.selection_text(pane);
                self.copy_to_clipboard(*dest, text);
            }
            CopyTextTo { text, destination } => {
                self.copy_to_clipboard(*destination, text.clone());
            }
            PasteFrom(source) => {
                self.paste_from_clipboard(pane, *source);
            }
            ActivateTabRelative(n) => {
                self.activate_tab_relative(*n, true)?;
            }
            ActivateTabRelativeNoWrap(n) => {
                self.activate_tab_relative(*n, false)?;
            }
            ActivateLastTab => self.activate_last_tab()?,
            DecreaseFontSize => self.decrease_font_size(),
            IncreaseFontSize => self.increase_font_size(),
            ResetFontSize => self.reset_font_size(),
            ResetFontAndWindowSize => {
                if let Some(w) = window.as_ref() {
                    self.reset_font_and_window_size(&w)?
                }
            }
            ActivateTab(n) => {
                self.activate_tab(*n)?;
            }
            ActivateWindow(n) => {
                self.activate_window(*n)?;
            }
            ActivateWindowRelative(n) => {
                self.activate_window_relative(*n, true)?;
            }
            ActivateWindowRelativeNoWrap(n) => {
                self.activate_window_relative(*n, false)?;
            }
            SendString(s) => mux::agent_typing::write(pane, s.as_bytes())?,
            SendKey(key) => {
                use keyevent::Key;
                let mods = key.mods;
                if let Key::Code(key) = self.win_key_code_to_termwiz_key_code(
                    &key.key.resolve(self.config.key_map_preference),
                ) {
                    pane.key_down(key, mods)?;
                }
            }
            Hide => {
                if let Some(w) = window.as_ref() {
                    w.hide();
                }
            }
            Show => {
                if let Some(w) = window.as_ref() {
                    w.show();
                }
            }
            CloseCurrentTab { confirm } => self.close_current_tab(*confirm),
            ParkCurrentTab => self.park_current_tab(),
            CloseCurrentPane { confirm } => self.close_current_pane(*confirm),
            Nop | DisableDefaultAssignment => {}
            ReloadConfiguration => config::reload(),
            MoveTab(n) => self.move_tab(*n)?,
            MoveTabRelative(n) => self.move_tab_relative(*n)?,
            ScrollByPage(n) => self.scroll_by_page(**n, pane)?,
            ScrollByLine(n) => self.scroll_by_line(*n, pane)?,
            ScrollByCurrentEventWheelDelta => self.scroll_by_current_event_wheel_delta(pane)?,
            ScrollToPrompt(n) => self.scroll_to_prompt(*n, pane)?,
            ScrollToTop => self.scroll_to_top(pane),
            ScrollToBottom => self.scroll_to_bottom(pane),
            ShowTabNavigator => self.show_tab_navigator(),
            ActivateNextTabNeedingAttention => {
                self.activate_tab_needing_attention(mux::AttentionQueueEnd::Newest)
            }
            ActivateOldestTabNeedingAttention => {
                self.activate_tab_needing_attention(mux::AttentionQueueEnd::Oldest)
            }
            ShowDebugOverlay => self.show_debug_overlay(),
            ShowLauncher => self.show_launcher(),
            ShowLauncherArgs(args) => {
                let title = args.title.clone().unwrap_or("Launcher".to_string());
                let args = LauncherActionArgs {
                    title: Some(title),
                    flags: args.flags,
                    help_text: args.help_text.clone(),
                    fuzzy_help_text: args.fuzzy_help_text.clone(),
                    alphabet: args.alphabet.clone(),
                };
                self.show_launcher_impl(args, 0);
            }
            HideApplication => {
                let con = Connection::get().expect("call on gui thread");
                con.hide_application();
            }
            QuitApplication => {
                let config = &self.config;
                log::info!("QuitApplication over here (window)");

                match config.window_close_confirmation {
                    WindowCloseConfirmation::NeverPrompt => {
                        let con = Connection::get().expect("call on gui thread");
                        con.terminate_message_loop();
                    }
                    WindowCloseConfirmation::AlwaysPrompt => {
                        let tab = match self.get_active_mux_tab() {
                            Some(tab) => tab,
                            None => anyhow::bail!("no active tab!?"),
                        };

                        let window = self.window.clone().unwrap();
                        let (overlay, future) = start_overlay(self, &tab, move |tab_id, term| {
                            confirm_quit_program(term, window, tab_id)
                        });
                        self.assign_overlay(tab.tab_id(), overlay);
                        promise::spawn::spawn(future).detach();
                    }
                }
            }
            SelectTextAtMouseCursor(mode) => self.select_text_at_mouse_cursor(*mode, pane),
            ExtendSelectionToMouseCursor(mode) => {
                self.extend_selection_at_mouse_cursor(*mode, pane)
            }
            ClearSelection => {
                self.clear_selection(pane);
            }
            StartWindowDrag => {
                self.window_drag_position = self.current_mouse_event.clone();
            }
            OpenLinkAtMouseCursor => {
                self.do_open_link_at_mouse_cursor(pane);
            }
            EmitEvent(name) => {
                self.emit_window_event(name, None);
            }
            CompleteSelectionOrOpenLinkAtMouseCursor(dest) => {
                let text = self.selection_text(pane);
                if !text.is_empty() {
                    self.copy_to_clipboard(*dest, text);
                    let window = self.window.as_ref().unwrap();
                    window.invalidate();
                } else {
                    self.do_open_link_at_mouse_cursor(pane);
                }
            }
            CompleteSelection(dest) => {
                let text = self.selection_text(pane);
                if !text.is_empty() {
                    self.copy_to_clipboard(*dest, text);
                    let window = self.window.as_ref().unwrap();
                    window.invalidate();
                }
            }
            ClearScrollback(erase_mode) => {
                pane.erase_scrollback(*erase_mode);
                let window = self.window.as_ref().unwrap();
                window.invalidate();
            }
            Search(pattern) => {
                if let Some(pane) = self.get_active_pane_or_overlay() {
                    let mut replace_current = false;
                    if let Some(existing) = pane.downcast_ref::<CopyOverlay>() {
                        let mut params = existing.get_params();
                        params.editing_search = true;
                        if !pattern.is_empty() {
                            params.pattern = self.resolve_search_pattern(pattern.clone(), &pane);
                        }
                        existing.apply_params(params);
                        replace_current = true;
                    } else {
                        let search = CopyOverlay::with_pane(
                            self,
                            &pane,
                            CopyModeParams {
                                pattern: self.resolve_search_pattern(pattern.clone(), &pane),
                                editing_search: true,
                            },
                        )?;
                        self.assign_overlay_for_pane(pane.pane_id(), search);
                    }
                    self.pane_state(pane.pane_id())
                        .overlay
                        .as_mut()
                        .map(|overlay| {
                            overlay.key_table_state.activate(KeyTableArgs {
                                name: "search_mode",
                                timeout_milliseconds: None,
                                replace_current,
                                one_shot: false,
                                until_unknown: false,
                                prevent_fallback: false,
                            });
                        });
                }
            }
            QuickSelect => {
                if let Some(pane) = self.get_active_pane_no_overlay() {
                    let qa = QuickSelectOverlay::with_pane(
                        self,
                        &pane,
                        &QuickSelectArguments::default(),
                    );
                    self.assign_overlay_for_pane(pane.pane_id(), qa);
                }
            }
            QuickSelectArgs(args) => {
                if let Some(pane) = self.get_active_pane_no_overlay() {
                    let qa = QuickSelectOverlay::with_pane(self, &pane, args);
                    self.assign_overlay_for_pane(pane.pane_id(), qa);
                }
            }
            ActivateCopyMode => {
                if let Some(pane) = self.get_active_pane_or_overlay() {
                    let mut replace_current = false;
                    if let Some(existing) = pane.downcast_ref::<CopyOverlay>() {
                        let mut params = existing.get_params();
                        params.editing_search = false;
                        existing.apply_params(params);
                        replace_current = true;
                    } else {
                        let copy = CopyOverlay::with_pane(
                            self,
                            &pane,
                            CopyModeParams {
                                pattern: MuxPattern::default(),
                                editing_search: false,
                            },
                        )?;
                        self.assign_overlay_for_pane(pane.pane_id(), copy);
                    }
                    self.pane_state(pane.pane_id())
                        .overlay
                        .as_mut()
                        .map(|overlay| {
                            overlay.key_table_state.activate(KeyTableArgs {
                                name: "copy_mode",
                                timeout_milliseconds: None,
                                replace_current,
                                one_shot: false,
                                until_unknown: false,
                                prevent_fallback: false,
                            });
                        });
                }
            }
            AdjustPaneSize(direction, amount) => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };

                let tab_id = tab.tab_id();

                if self.tab_state(tab_id).overlay.is_none() {
                    tab.adjust_pane_size(*direction, *amount);
                }
            }
            ActivatePaneByIndex(index) => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };

                let tab_id = tab.tab_id();

                if self.tab_state(tab_id).overlay.is_none() {
                    let panes = tab.iter_panes();
                    if panes.iter().position(|p| p.index == *index).is_some() {
                        self.activate_local_pane_index(&tab, *index);
                    }
                }
            }
            ActivatePaneDirection(direction) => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };

                let tab_id = tab.tab_id();

                if self.tab_state(tab_id).overlay.is_none() {
                    self.activate_local_pane_direction(&tab, *direction);
                }
            }
            TogglePaneZoomState => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };
                tab.toggle_zoom();
            }
            SetPaneZoomState(zoomed) => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };
                tab.set_zoomed(*zoomed);
            }
            SwitchWorkspaceRelative(delta) => {
                let mux = Mux::get();
                let workspace = mux.active_workspace();
                let workspaces = mux.iter_workspaces();
                let idx = workspaces.iter().position(|w| *w == workspace).unwrap_or(0);
                let new_idx = idx as isize + delta;
                let new_idx = if new_idx < 0 {
                    workspaces.len() as isize + new_idx
                } else {
                    new_idx
                };
                let new_idx = new_idx as usize % workspaces.len();
                if let Some(w) = workspaces.get(new_idx) {
                    front_end().switch_workspace(w);
                }
            }
            SwitchToWorkspace { name, spawn } => {
                let activity = crate::Activity::new();
                let mux = Mux::get();
                let name = name
                    .as_ref()
                    .map(|name| name.to_string())
                    .unwrap_or_else(|| mux.generate_workspace_name());
                let switcher = crate::frontend::WorkspaceSwitcher::new(&name);
                mux.set_active_workspace(&name);

                if mux.iter_windows_in_workspace(&name).is_empty() {
                    let spawn = spawn.as_ref().map(|s| s.clone()).unwrap_or_default();
                    let size = self.terminal_size;
                    let term_config = Arc::new(TermConfig::with_config(self.config.clone()));
                    let src_window_id = self.mux_window_id;

                    promise::spawn::spawn(async move {
                        if let Err(err) = crate::spawn::spawn_command_internal(
                            spawn,
                            SpawnWhere::NewWindow,
                            size,
                            Some(src_window_id),
                            term_config,
                        )
                        .await
                        {
                            log::error!("Failed to spawn: {:#}", err);
                        }
                        switcher.do_switch();
                        drop(activity);
                    })
                    .detach();
                } else {
                    switcher.do_switch();
                }
            }
            DetachDomain(domain) => {
                let domain = Mux::get().resolve_spawn_tab_domain(Some(pane.pane_id()), domain)?;
                domain.detach()?;
            }
            AttachDomain(domain) => {
                let window = self.mux_window_id;
                let domain = domain.to_string();
                let dpi = self.dimensions.dpi as u32;

                promise::spawn::spawn(async move {
                    let mux = Mux::get();
                    let domain = mux
                        .get_domain_by_name(&domain)
                        .ok_or_else(|| anyhow!("{} is not a valid domain name", domain))?;
                    domain.attach(Some(window)).await?;

                    let have_panes_in_domain = mux
                        .iter_panes()
                        .iter()
                        .any(|p| p.domain_id() == domain.domain_id());

                    if !have_panes_in_domain {
                        let config = config::configuration();
                        let _tab = domain
                            .spawn(
                                config.initial_size(
                                    dpi,
                                    Some(crate::cell_pixel_dims(&config, dpi as f64)?),
                                ),
                                None,
                                None,
                                window,
                            )
                            .await?;
                    }

                    Result::<(), anyhow::Error>::Ok(())
                })
                .detach();
            }
            CopyMode(_) => {
                // NOP here; handled by the overlay directly
            }
            RotatePanes(direction) => {
                let tab = match self.get_active_mux_tab() {
                    Some(tab) => tab,
                    None => return Ok(PerformAssignmentResult::Handled),
                };
                match direction {
                    RotationDirection::Clockwise => tab.rotate_clockwise(),
                    RotationDirection::CounterClockwise => tab.rotate_counter_clockwise(),
                }
            }
            SplitPane(split) => {
                log::trace!("SplitPane {:?}", split);
                self.spawn_command(
                    &split.command,
                    SpawnWhere::SplitPane(SplitRequest {
                        direction: match split.direction {
                            PaneDirection::Down | PaneDirection::Up => SplitDirection::Vertical,
                            PaneDirection::Left | PaneDirection::Right => {
                                SplitDirection::Horizontal
                            }
                            PaneDirection::Next | PaneDirection::Prev => {
                                log::error!(
                                    "Invalid direction {:?} for SplitPane",
                                    split.direction
                                );
                                return Ok(PerformAssignmentResult::Handled);
                            }
                        },
                        target_is_second: match split.direction {
                            PaneDirection::Down | PaneDirection::Right => true,
                            PaneDirection::Up | PaneDirection::Left => false,
                            PaneDirection::Next | PaneDirection::Prev => unreachable!(),
                        },
                        size: match split.size {
                            SplitSize::Percent(n) => MuxSplitSize::Percent(n),
                            SplitSize::Cells(n) => MuxSplitSize::Cells(n),
                        },
                        top_level: split.top_level,
                    }),
                );
            }
            PaneSelect(args) => {
                let modal = crate::termwindow::paneselect::PaneSelector::new(self, args);
                self.set_modal(Rc::new(modal));
            }
            CharSelect(args) => {
                let modal = crate::termwindow::charselect::CharSelector::new(self, args);
                self.set_modal(Rc::new(modal));
            }
            ResetTerminal => {
                pane.perform_actions(vec![termwiz::escape::Action::Esc(
                    termwiz::escape::Esc::Code(termwiz::escape::EscCode::FullReset),
                )]);
            }
            OpenUri(link) => {
                wakterm_open_url::open_url(link);
            }
            ActivateCommandPalette => {
                let modal = crate::termwindow::palette::CommandPalette::new(self);
                self.set_modal(Rc::new(modal));
            }
            PromptInputLine(args) => self.show_prompt_input_line(args),
            PromptRenameTab => self.show_prompt_rename_tab(),
            InputSelector(args) => self.show_input_selector(args),
            Confirmation(args) => self.show_confirmation(args),
        };
        Ok(PerformAssignmentResult::Handled)
    }

    fn do_open_link_at_mouse_cursor(&self, pane: &Arc<dyn Pane>) {
        // They clicked on a link, so let's open it!
        // We need to ensure that we spawn the `open` call outside of the context
        // of our window loop; on Windows it can cause a panic due to
        // triggering our WndProc recursively.
        // We get that assurance for free as part of the async dispatch that we
        // perform below; here we allow the user to define an `open-uri` event
        // handler that can bypass the normal `open_url` functionality.
        if let Some(link) = self.current_highlight.as_ref().cloned() {
            let window = GuiWin::new(self);
            let pane = MuxPane(pane.pane_id());

            async fn open_uri(
                lua: Option<Rc<mlua::Lua>>,
                window: GuiWin,
                pane: MuxPane,
                link: String,
            ) -> anyhow::Result<()> {
                let default_click = match lua {
                    Some(lua) => {
                        let args = lua.pack_multi((window, pane, link.clone()))?;
                        config::lua::emit_event(&lua, ("open-uri".to_string(), args))
                            .await
                            .map_err(|e| {
                                log::error!("while processing open-uri event: {:#}", e);
                                e
                            })?
                    }
                    None => true,
                };
                if default_click {
                    log::info!("clicking {}", link);
                    wakterm_open_url::open_url(&link);
                }
                Ok(())
            }

            promise::spawn::spawn(config::with_lua_config_on_main_thread(move |lua| {
                open_uri(lua, window, pane, link.uri().to_string())
            }))
            .detach();
        }
    }
    fn close_current_pane(&mut self, confirm: bool) {
        let mux_window_id = self.mux_window_id;
        let mux = Mux::get();
        let pane = match self.get_active_pane_no_overlay() {
            Some(p) => p,
            None => return,
        };

        let pane_id = pane.pane_id();
        if confirm && !pane.can_close_without_prompting(CloseReason::Pane) {
            let window = self.window.clone().unwrap();
            let (overlay, future) = start_overlay_pane(self, &pane, move |pane_id, term| {
                confirm_close_pane(pane_id, term, mux_window_id, window)
            });
            self.assign_overlay_for_pane(pane_id, overlay);
            promise::spawn::spawn(future).detach();
        } else {
            mux.remove_pane(pane_id);
        }
    }

    fn close_specific_tab(&mut self, tab_idx: usize, confirm: bool) {
        let mux = Mux::get();
        let mux_window_id = self.mux_window_id;
        let tab = match self
            .display_tab_ids()
            .get(tab_idx)
            .and_then(|tab_id| mux.get_tab(*tab_id))
        {
            Some(tab) => tab,
            None => return,
        };

        let tab_id = tab.tab_id();
        if confirm && !tab.can_close_without_prompting(CloseReason::Tab) {
            if self.activate_tab(tab_idx as isize).is_err() {
                return;
            }

            let window = self.window.clone().unwrap();
            let (overlay, future) = start_overlay(self, &tab, move |tab_id, term| {
                confirm_close_tab(tab_id, term, mux_window_id, window)
            });
            self.assign_overlay(tab_id, overlay);
            promise::spawn::spawn(future).detach();
        } else {
            mux.remove_tab(tab_id);
        }
    }

    fn close_current_tab(&mut self, confirm: bool) {
        let mux = Mux::get();
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return,
        };
        let tab_id = tab.tab_id();
        let mux_window_id = self.mux_window_id;
        if confirm && !tab.can_close_without_prompting(CloseReason::Tab) {
            let window = self.window.clone().unwrap();
            let (overlay, future) = start_overlay(self, &tab, move |tab_id, term| {
                confirm_close_tab(tab_id, term, mux_window_id, window)
            });
            self.assign_overlay(tab_id, overlay);
            promise::spawn::spawn(future).detach();
        } else {
            mux.remove_tab(tab_id);
        }
    }

    fn park_current_tab(&mut self) {
        let mux = Mux::get();
        let Some(tab) = self.get_active_mux_tab() else {
            return;
        };
        if let Err(err) = mux.set_tab_parked(self.mux_window_id, tab.tab_id(), true) {
            log::warn!("cannot park current tab: {err:#}");
            wakterm_toast_notification::show(wakterm_toast_notification::ToastNotification {
                title: "Cannot park tab".to_string(),
                message: err.to_string(),
                url: None,
                timeout: Some(Duration::from_secs(5)),
            });
        }
    }

    pub fn pane_state(&self, pane_id: PaneId) -> RefMut<'_, PaneState> {
        RefMut::map(self.pane_state.borrow_mut(), |state| {
            state.entry(pane_id).or_insert_with(PaneState::default)
        })
    }

    pub fn tab_state(&self, tab_id: TabId) -> RefMut<'_, TabState> {
        RefMut::map(self.tab_state.borrow_mut(), |state| {
            state.entry(tab_id).or_insert_with(TabState::default)
        })
    }

    /// Resize overlays to match their corresponding tab/pane dimensions
    pub fn resize_overlays(&self) {
        let mux = Mux::get();
        for (_, state) in self.tab_state.borrow().iter() {
            if let Some(overlay) = state.overlay.as_ref().map(|o| &o.pane) {
                overlay.resize(self.terminal_size).ok();
            }
        }
        for (pane_id, state) in self.pane_state.borrow().iter() {
            if let Some(overlay) = state.overlay.as_ref().map(|o| &o.pane) {
                if let Some(pane) = mux.get_pane(*pane_id) {
                    let dims = pane.get_dimensions();
                    overlay
                        .resize(TerminalSize {
                            cols: dims.cols,
                            rows: dims.viewport_rows,
                            dpi: self.terminal_size.dpi,
                            pixel_height: (self.terminal_size.pixel_height
                                / self.terminal_size.rows)
                                * dims.viewport_rows,
                            pixel_width: (self.terminal_size.pixel_width / self.terminal_size.cols)
                                * dims.cols,
                        })
                        .ok();
                }
            }
        }
    }

    pub fn get_viewport(&self, pane_id: PaneId) -> Option<StableRowIndex> {
        self.pane_state(pane_id).viewport
    }

    pub fn set_viewport(
        &mut self,
        pane_id: PaneId,
        position: Option<StableRowIndex>,
        dims: RenderableDimensions,
    ) {
        let pos = match position {
            Some(pos) => {
                // Drop out of scrolling mode if we're off the bottom
                if pos >= dims.physical_top {
                    None
                } else {
                    Some(pos.max(dims.scrollback_top))
                }
            }
            None => None,
        };

        let mut state = self.pane_state(pane_id);
        if pos != state.viewport {
            state.viewport = pos;

            // This is a bit gross.  If we add other overlays that need this information,
            // this should get extracted out into a trait
            if let Some(overlay) = state.overlay.as_ref() {
                if let Some(copy) = overlay.pane.downcast_ref::<CopyOverlay>() {
                    copy.viewport_changed(pos);
                } else if let Some(qs) = overlay.pane.downcast_ref::<QuickSelectOverlay>() {
                    qs.viewport_changed(pos);
                }
            }
        }
        self.window.as_ref().unwrap().invalidate();
    }

    fn maybe_scroll_to_bottom_for_input(&mut self, pane: &Arc<dyn Pane>) {
        if self.config.scroll_to_bottom_on_input {
            self.scroll_to_bottom(pane);
        }
    }

    fn scroll_to_top(&mut self, pane: &Arc<dyn Pane>) {
        let dims = pane.get_dimensions();
        self.set_viewport(pane.pane_id(), Some(dims.scrollback_top), dims);
    }

    fn scroll_to_bottom(&mut self, pane: &Arc<dyn Pane>) {
        self.pane_state(pane.pane_id()).viewport = None;
    }

    /// Sizes a tab to the window when it is painted after another tab, in
    /// case its size fell out of step with the window's, as it can after the
    /// GUI applies a size from the server. Only when the shown tab changes,
    /// so that two clients whose windows differ in size, showing the same
    /// tab, do not resize it back and forth. The first tab a window shows is
    /// sized by the window's own setup.
    pub(crate) fn fit_newly_shown_tab(&mut self) {
        let Some(tab) = self
            .get_active_mux_tab()
            .filter(|tab| !Self::is_mirrored(tab))
        else {
            return;
        };
        let (size, window) = (tab.get_size(), self.terminal_size);
        if shown_tab_needs_fitting(&mut self.last_shown_tab, tab.tab_id(), size, window) {
            log::info!(
                "tab {} is {}x{} in a {}x{} window; resizing it to the window",
                tab.tab_id(),
                size.cols,
                size.rows,
                window.cols,
                window.rows
            );
            tab.resize(window);
        }
    }

    /// Sizes the window's tabs to the window. A mux server decides the
    /// size of the tabs it owns, from the sizes of the windows its clients
    /// show them in, and sends each tab's size back, so the window only
    /// reports its size to each server whose tabs it holds. Any other tab is
    /// sized here when shown, here or by `fit_newly_shown_tab`, since
    /// resizing it rewraps its scrollback on this thread.
    fn resize_shown_tab(&mut self) {
        self.report_window_size(self.focused.is_some());
        if let Some(tab) = self.get_active_mux_tab() {
            if !Self::is_mirrored(&tab) {
                tab.resize(self.terminal_size);
            }
            self.last_shown_tab = Some(tab.tab_id());
        }
    }

    /// Records the window's size, and whether it has focus, on its mux
    /// window, where each mux server's client domain finds it to tell a
    /// server that has not had it, as on connecting or reconnecting.
    fn record_shown_size(&self) {
        let size = self.terminal_size;
        if size.rows == 0 || size.cols == 0 {
            return;
        }
        if let Some(mut window) = Mux::get().get_window_mut(self.mux_window_id) {
            window.set_shown_size(size, self.focused.is_some());
        }
    }

    /// Records the window's size and tells each mux server whose tabs this
    /// window holds, and, with `in_use`, that this is the client in use.
    fn report_window_size(&self, in_use: bool) {
        self.record_shown_size();
        let size = self.terminal_size;
        if size.rows == 0 || size.cols == 0 {
            return;
        }
        let mux = Mux::get();
        let Some(window) = mux.get_window(self.mux_window_id) else {
            return;
        };
        let domains = window
            .iter()
            .filter_map(|tab| tab.get_active_pane())
            .map(|pane| pane.domain_id())
            .collect::<std::collections::BTreeSet<_>>();
        drop(window);
        for domain_id in domains {
            if let Some(domain) = mux.get_domain(domain_id) {
                if let Some(client) = domain.downcast_ref::<wakterm_client::domain::ClientDomain>()
                {
                    client.set_window_size(self.mux_window_id, size, in_use);
                }
            }
        }
    }

    /// Whether the tab mirrors a mux server's tab, which that server sizes.
    fn is_mirrored(tab: &Tab) -> bool {
        let mux = Mux::get();
        tab.get_active_pane()
            .and_then(|pane| mux.get_domain(pane.domain_id()))
            .is_some_and(|domain| {
                domain
                    .downcast_ref::<wakterm_client::domain::ClientDomain>()
                    .is_some_and(|client| client.local_to_remote_tab_id(tab.tab_id()).is_some())
            })
    }

    fn get_active_mux_tab(&self) -> Option<Arc<Tab>> {
        let mux = Mux::get();
        mux.get_active_tab_for_window_for_current_identity(self.mux_window_id)
            .filter(|tab| {
                mux.get_window(self.mux_window_id)
                    .is_some_and(|window| !window.is_tab_parked(tab.tab_id()))
            })
            .or_else(|| mux.get_tab(*self.display_tab_ids().first()?))
    }

    fn active_tab_id(&self) -> Option<TabId> {
        Mux::get()
            .get_active_tab_for_window_for_current_identity(self.mux_window_id)
            .map(|tab| tab.tab_id())
    }

    fn last_active_tab_id(&self) -> Option<TabId> {
        let mux = Mux::get();
        let view_id = mux.active_view_id()?;
        mux.get_last_active_tab_id_for_window_for_client(view_id.as_ref(), self.mux_window_id)
    }

    fn get_active_tab_index(&self) -> Option<usize> {
        self.active_tab_position(&self.display_tab_ids())
    }

    /// The active tab's position in `tab_ids`, falling back to the first tab
    /// when the active tab is not among them.
    fn active_tab_position(&self, tab_ids: &[TabId]) -> Option<usize> {
        display_position(tab_ids, self.active_tab_id())
            .or_else(|| (!tab_ids.is_empty()).then_some(0))
    }

    fn get_last_active_tab_index(&self) -> Option<usize> {
        display_position(&self.display_tab_ids(), self.last_active_tab_id())
    }

    fn get_active_pane_no_overlay(&self) -> Option<Arc<dyn Pane>> {
        let tab = self.get_active_mux_tab()?;
        Mux::get().get_active_pane_for_tab_for_current_identity(self.mux_window_id, tab.tab_id())
    }

    fn activate_local_pane_index(&mut self, tab: &Arc<Tab>, pane_index: usize) {
        let Some(pos) = tab.iter_panes().into_iter().find(|p| p.index == pane_index) else {
            return;
        };
        let pane_id = pos.pane.pane_id();
        tab.set_active_idx_no_notify(pane_index);

        let mux = Mux::get();
        if let Some(client_id) = mux.active_identity() {
            if let Err(err) = mux.set_focused_pane_for_client(client_id.as_ref(), pane_id) {
                log::error!("failed to set focused pane {pane_id}: {err:#}");
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    fn activate_local_pane_direction(&mut self, tab: &Arc<Tab>, direction: PaneDirection) {
        let before = tab.get_active_pane().map(|pane| pane.pane_id());
        tab.activate_pane_direction_no_notify(direction);
        let after = tab.get_active_pane().map(|pane| pane.pane_id());
        if let Some(pane_id) = after.filter(|pane_id| Some(*pane_id) != before) {
            let mux = Mux::get();
            if let Some(client_id) = mux.active_identity() {
                if let Err(err) = mux.set_focused_pane_for_client(client_id.as_ref(), pane_id) {
                    log::error!("failed to set focused pane {pane_id}: {err:#}");
                }
            }
        }
    }

    /// Returns a Pane that we can interact with; this will typically be
    /// the active tab for the window, but if the window has a tab-wide
    /// overlay (such as the launcher / tab navigator),
    /// then that will be returned instead.  Otherwise, if the pane has
    /// an active overlay (such as search or copy mode) then that will
    /// be returned.
    pub fn get_active_pane_or_overlay(&self) -> Option<Arc<dyn Pane>> {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return None,
        };

        let tab_id = tab.tab_id();

        if let Some(tab_overlay) = self
            .tab_state(tab_id)
            .overlay
            .as_ref()
            .map(|overlay| overlay.pane.clone())
        {
            Some(tab_overlay)
        } else {
            let pane = self.get_active_pane_no_overlay()?;
            let pane_id = pane.pane_id();
            self.pane_state(pane_id)
                .overlay
                .as_ref()
                .map(|overlay| overlay.pane.clone())
                .or_else(|| Some(pane))
        }
    }

    fn get_splits(&mut self) -> Vec<PositionedSplit> {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return vec![],
        };

        let tab_id = tab.tab_id();

        if self.tab_state(tab_id).overlay.is_some() {
            vec![]
        } else {
            tab.iter_splits()
        }
    }

    fn pos_pane_to_pane_info(pos: &PositionedPane) -> PaneInformation {
        PaneInformation {
            pane_id: pos.pane.pane_id(),
            pane_index: pos.index,
            is_active: pos.is_active,
            is_zoomed: pos.is_zoomed,
            has_unseen_output: pos.pane.has_unseen_output(),
            left: pos.left,
            top: pos.top,
            width: pos.width,
            height: pos.height,
            pixel_width: pos.pixel_width,
            pixel_height: pos.pixel_height,
            title: pos.pane.get_title(),
            user_vars: pos.pane.copy_user_vars(),
            progress: pos.pane.get_progress(),
        }
    }

    fn get_tab_information(&mut self) -> Vec<TabInformation> {
        let mux = Mux::get();
        let tab_ids = self.display_tab_ids();
        let tab_index = self.active_tab_position(&tab_ids);
        let last_active_idx = display_position(&tab_ids, self.last_active_tab_id());
        let effective_titles = mux.effective_tab_titles_for_window(self.mux_window_id);
        let display_titles = mux.display_tab_titles_for_window(self.mux_window_id);

        let mut tabs: Vec<TabInformation> = tab_ids
            .iter()
            .filter_map(|tab_id| mux.get_tab(*tab_id))
            .enumerate()
            .map(|(idx, tab)| {
                let panes = self.get_pos_panes_for_tab(&tab);
                let active_pane = panes.iter().find(|p| p.is_active);
                let harness_icons: Vec<TabHarnessIcon> = mux
                    .visible_harness_icons_for_tab(tab.tab_id(), None)
                    .into_iter()
                    .filter_map(TabHarnessIcon::from_agent_harness)
                    .collect();
                let badge = mux.tab_badge_state_for_current_identity(tab.tab_id());
                let needs_attention = badge.needs_attention;
                let agents_working = mux.tab_agents_working(tab.tab_id());
                let agents_reviewed = badge.waiting_on_user && !badge.needs_attention;

                TabInformation {
                    tab_index: idx,
                    tab_id: tab.tab_id(),
                    is_active: tab_index == Some(idx),
                    is_last_active: last_active_idx == Some(idx),
                    window_id: self.mux_window_id,
                    effective_title: effective_titles
                        .get(&tab.tab_id())
                        .cloned()
                        .unwrap_or_default(),
                    tab_title: display_titles
                        .get(&tab.tab_id())
                        .cloned()
                        .unwrap_or_default(),
                    harness_icons,
                    needs_attention,
                    agents_working,
                    agents_reviewed,
                    assigned_color: None,
                    active_pane: active_pane.map(|pane| {
                        let mut info = Self::pos_pane_to_pane_info(pane);
                        if let Some(title) = mux.agent_folder_title_for_pane(info.pane_id) {
                            info.title = title;
                        }
                        info
                    }),
                }
            })
            .collect();

        for tab in &tabs {
            log::trace!(
                "get_tab_information tab_id={} title={:?} active={} harness_icons={:?} active_pane_id={:?}",
                tab.tab_id,
                tab.tab_title,
                tab.is_active,
                tab.harness_icons,
                tab.active_pane.as_ref().map(|p| p.pane_id)
            );
        }

        assign_tab_colors(&self.config, &mut tabs);
        tabs
    }

    fn get_pane_information(&self) -> Vec<PaneInformation> {
        self.get_panes_to_render()
            .iter()
            .map(Self::pos_pane_to_pane_info)
            .collect()
    }

    fn get_pos_panes_for_tab(&self, tab: &Arc<Tab>) -> Vec<PositionedPane> {
        let tab_id = tab.tab_id();

        if let Some(pane) = self
            .tab_state(tab_id)
            .overlay
            .as_ref()
            .map(|overlay| overlay.pane.clone())
        {
            let size = tab.get_size();
            vec![PositionedPane {
                index: 0,
                is_active: true,
                is_zoomed: false,
                left: 0,
                top: 0,
                width: size.cols as _,
                height: size.rows as _,
                pixel_width: size.cols as usize * self.render_metrics.cell_size.width as usize,
                pixel_height: size.rows as usize * self.render_metrics.cell_size.height as usize,
                pane,
            }]
        } else {
            let mut panes = tab.iter_panes();
            for p in &mut panes {
                if let Some(overlay) = self.pane_state(p.pane.pane_id()).overlay.as_ref() {
                    p.pane = Arc::clone(&overlay.pane);
                }
            }
            panes
        }
    }

    fn get_panes_to_render(&self) -> Vec<PositionedPane> {
        let tab = match self.get_active_mux_tab() {
            Some(tab) => tab,
            None => return vec![],
        };

        self.get_pos_panes_for_tab(&tab)
    }

    /// if pane_id.is_none(), removes any overlay for the specified tab.
    /// Otherwise: if the overlay is the specified pane for that tab, remove it.
    fn cancel_overlay_for_tab(&mut self, tab_id: TabId, pane_id: Option<PaneId>) {
        if pane_id.is_some() {
            let current = self
                .tab_state(tab_id)
                .overlay
                .as_ref()
                .map(|o| o.pane.pane_id());
            if current != pane_id {
                return;
            }
        }
        if let Some(overlay) = self.tab_state(tab_id).overlay.take() {
            Mux::get().remove_pane(overlay.pane.pane_id());
        }
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    pub fn schedule_cancel_overlay(window: Window, tab_id: TabId, pane_id: Option<PaneId>) {
        window.notify(TermWindowNotif::CancelOverlayForTab { tab_id, pane_id });
    }

    fn cancel_overlay_for_pane(&mut self, pane_id: PaneId) {
        if let Some(overlay) = self.pane_state(pane_id).overlay.take() {
            // Ungh, when I built the CopyOverlay, its pane doesn't get
            // added to the mux and instead it reports the overlaid
            // pane id.  Take care to avoid killing ourselves off
            // when closing the CopyOverlay
            if pane_id != overlay.pane.pane_id() {
                Mux::get().remove_pane(overlay.pane.pane_id());
            }
        }
        if let Some(window) = self.window.as_ref() {
            window.invalidate();
        }
    }

    pub fn schedule_cancel_overlay_for_pane(window: Window, pane_id: PaneId) {
        window.notify(TermWindowNotif::CancelOverlayForPane(pane_id));
    }

    pub fn assign_overlay_for_pane(&mut self, pane_id: PaneId, pane: Arc<dyn Pane>) {
        self.cancel_overlay_for_pane(pane_id);
        self.pane_state(pane_id).overlay.replace(OverlayState {
            pane,
            key_table_state: KeyTableState::default(),
        });
        self.update_title();
    }

    pub fn assign_overlay(&mut self, tab_id: TabId, overlay: Arc<dyn Pane>) {
        self.cancel_overlay_for_tab(tab_id, None);
        self.tab_state(tab_id).overlay.replace(OverlayState {
            pane: overlay,
            key_table_state: KeyTableState::default(),
        });
        self.update_title();
    }

    fn resolve_search_pattern(&self, pattern: Pattern, pane: &Arc<dyn Pane>) -> MuxPattern {
        match pattern {
            Pattern::CaseSensitiveString(s) => MuxPattern::CaseSensitiveString(s),
            Pattern::CaseInSensitiveString(s) => MuxPattern::CaseInSensitiveString(s),
            Pattern::Regex(s) => MuxPattern::Regex(s),
            Pattern::CurrentSelectionOrEmptyString => {
                let text = self.selection_text(pane);
                let first_line = text
                    .lines()
                    .next()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                MuxPattern::CaseSensitiveString(first_line)
            }
        }
    }
}

impl Drop for TermWindow {
    fn drop(&mut self) {
        // Mark the mux subscription as dead.
        // (will actually unsubscribe on the next notif from mux)
        self.mux_subscription_dead.store(true, Ordering::Relaxed);
        self.clear_all_overlays();
        if let Some(window) = self.window.take() {
            if let Some(fe) = try_front_end() {
                fe.forget_known_window(&window);
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        default_window_title, display_position, tab_bar_position_override, PaneInformation,
        Progress, TabInformation,
    };
    use std::collections::HashMap;
    use wakterm_dynamic::Value;

    #[test]
    fn display_position_finds_tabs_by_id() {
        let tab_ids = [7, 3, 9];
        assert_eq!(display_position(&tab_ids, Some(7)), Some(0));
        assert_eq!(display_position(&tab_ids, Some(9)), Some(2));
        assert_eq!(display_position(&tab_ids, Some(4)), None);
        assert_eq!(display_position(&tab_ids, None), None);
        assert_eq!(display_position(&[], Some(7)), None);
    }

    #[test]
    fn tab_bar_position_toggle_returns_to_the_configured_position() {
        let bottom_override = tab_bar_position_override(&Value::Null, true, false).unwrap();
        let Value::Object(bottom) = &bottom_override else {
            panic!("expected a window config override");
        };
        assert_eq!(
            bottom.get_by_str("tab_bar_at_bottom"),
            Some(&Value::Bool(true))
        );

        assert_eq!(
            tab_bar_position_override(&bottom_override, false, false).unwrap(),
            Value::Null
        );

        let top_override = tab_bar_position_override(&Value::Null, false, true).unwrap();
        assert_eq!(
            tab_bar_position_override(&top_override, true, true).unwrap(),
            Value::Null
        );
    }

    fn pane_with_title(title: &str) -> PaneInformation {
        PaneInformation {
            pane_id: 0,
            pane_index: 0,
            is_active: true,
            is_zoomed: false,
            has_unseen_output: false,
            left: 0,
            top: 0,
            width: 0,
            height: 0,
            pixel_width: 0,
            pixel_height: 0,
            title: title.to_string(),
            user_vars: HashMap::new(),
            progress: Progress::default(),
        }
    }

    fn tab_info(tab_title: &str, active_pane_title: Option<&str>) -> TabInformation {
        TabInformation {
            tab_id: 0,
            tab_index: 0,
            is_active: true,
            is_last_active: false,
            active_pane: active_pane_title.map(pane_with_title),
            harness_icons: vec![],
            needs_attention: false,
            agents_working: false,
            agents_reviewed: false,
            assigned_color: None,
            window_id: 0,
            effective_title: tab_title.to_string(),
            tab_title: tab_title.to_string(),
        }
    }

    #[test]
    fn a_closed_tab_passes_focus_to_its_neighbor_in_the_shown_order() {
        use super::activity_order_neighbor;
        // The tab bar showed tabs 5, 2, 9, 7 in activity order.
        let shown = [5, 2, 9, 7];
        // Closing 2 activates 9, the next one shown, though in the window's
        // own order 2 may sit next to a different tab.
        assert_eq!(activity_order_neighbor(&shown, 2, &[5, 9, 7]), Some(9));
        // The last tab shown passes focus to the one before it.
        assert_eq!(activity_order_neighbor(&shown, 7, &[5, 2, 9]), Some(9));
        // A neighbor that closed or was hidden too is skipped.
        assert_eq!(activity_order_neighbor(&shown, 2, &[5, 7]), Some(7));
        assert_eq!(activity_order_neighbor(&shown, 7, &[5]), Some(5));
        // Nothing left, or a tab that was not shown.
        assert_eq!(activity_order_neighbor(&shown, 2, &[]), None);
        assert_eq!(activity_order_neighbor(&shown, 4, &[5, 2]), None);
    }

    #[test]
    fn a_parked_tab_returns_only_for_a_turn_completed_after_it_was_parked() {
        use super::tabs_whose_turn_ended;
        use chrono::{TimeZone, Utc};
        let at = |minute| Utc.with_ymd_and_hms(2026, 11, 8, 12, minute, 0).unwrap();
        let mut baselines = HashMap::new();
        // Seen parked at 12:01. Tab 1 last completed a turn before that, and
        // tab 2 never has; neither returns.
        let mut last_turns = HashMap::from([(1, at(0))]);
        assert!(tabs_whose_turn_ended(&mut baselines, &[1, 2], &last_turns, at(1)).is_empty());
        assert!(tabs_whose_turn_ended(&mut baselines, &[1, 2], &last_turns, at(2)).is_empty());
        // Both complete a turn while parked, and return.
        last_turns.insert(1, at(5));
        last_turns.insert(2, at(6));
        assert_eq!(
            tabs_whose_turn_ended(&mut baselines, &[1, 2], &last_turns, at(7)),
            [1, 2]
        );
        // Parked again, tab 1 waits for a turn completed after that.
        assert!(tabs_whose_turn_ended(&mut baselines, &[1], &last_turns, at(8)).is_empty());
        last_turns.insert(1, at(9));
        assert_eq!(
            tabs_whose_turn_ended(&mut baselines, &[1], &last_turns, at(10)),
            [1]
        );
        // A tab unparked by hand is forgotten.
        assert!(tabs_whose_turn_ended(&mut baselines, &[], &last_turns, at(11)).is_empty());
        assert!(baselines.is_empty());

        // After a mux restart a tab is seen parked under a new ID before its
        // agent's earlier turns are known; learning them does not return it.
        let mut baselines = HashMap::new();
        let mut last_turns = HashMap::new();
        assert!(tabs_whose_turn_ended(&mut baselines, &[3], &last_turns, at(30)).is_empty());
        last_turns.insert(3, at(20));
        assert!(tabs_whose_turn_ended(&mut baselines, &[3], &last_turns, at(31)).is_empty());
        last_turns.insert(3, at(32));
        assert_eq!(
            tabs_whose_turn_ended(&mut baselines, &[3], &last_turns, at(33)),
            [3]
        );
    }

    #[test]
    fn effective_title_prefers_explicit_tab_title() {
        let tab = tab_info("my-tab", Some("zsh"));
        assert_eq!(tab.effective_title(), "my-tab");
    }

    #[test]
    fn effective_title_ignores_display_decoration() {
        let mut tab = tab_info("application", Some("zsh"));
        tab.tab_title = "⠹ application".to_string();
        assert_eq!(tab.effective_title(), "application");
    }

    #[test]
    fn effective_title_uses_active_pane_title_when_tab_title_is_empty() {
        let tab = tab_info("", Some("wezterm"));
        assert_eq!(tab.effective_title(), "wezterm");
    }

    #[test]
    fn effective_title_returns_empty_when_neither_title_exists() {
        let tab = tab_info("", None);
        assert_eq!(tab.effective_title(), "");
    }

    #[test]
    fn default_window_title_prefers_explicit_tab_title() {
        let tab = tab_info("my-tab", Some("zsh"));
        let pane = pane_with_title("zsh");
        assert_eq!(default_window_title(Some(&tab), Some(&pane), 1), "my-tab");
    }

    #[test]
    fn default_window_title_includes_tab_index_for_multiple_tabs() {
        let mut tab = tab_info("build", Some("bash"));
        tab.tab_index = 1;
        let pane = pane_with_title("bash");
        assert_eq!(
            default_window_title(Some(&tab), Some(&pane), 3),
            "[2/3] build"
        );
    }

    #[test]
    fn default_window_title_falls_back_to_active_pane_title() {
        let tab = tab_info("", Some("wezterm"));
        let pane = pane_with_title("wezterm");
        assert_eq!(default_window_title(Some(&tab), Some(&pane), 1), "wezterm");
    }
}

/// Whether the tab about to be painted, `tab_id` of size `tab`, needs
/// resizing to the `window`: only when it differs from the tab painted
/// last, recorded in `last_shown`, and from the window's size.
fn shown_tab_needs_fitting(
    last_shown: &mut Option<TabId>,
    tab_id: TabId,
    tab: TerminalSize,
    window: TerminalSize,
) -> bool {
    if last_shown
        .replace(tab_id)
        .map_or(true, |shown| shown == tab_id)
    {
        return false;
    }
    let cells = |size: TerminalSize| (size.rows, size.cols, size.pixel_width, size.pixel_height);
    window.rows > 0 && window.cols > 0 && cells(tab) != cells(window)
}

#[cfg(test)]
mod shown_tab_test {
    use super::*;

    fn size(cols: usize, rows: usize) -> TerminalSize {
        TerminalSize {
            cols,
            rows,
            pixel_width: cols * 8,
            pixel_height: rows * 18,
            dpi: 96,
        }
    }

    #[test]
    fn a_tab_is_fitted_to_the_window_when_shown_after_another() {
        let window = size(228, 63);
        let mut last_shown = None;
        // The first tab a window shows is left to the window's setup.
        assert!(!shown_tab_needs_fitting(
            &mut last_shown,
            1,
            size(238, 57),
            window
        ));
        // Painting the same tab again never resizes it, so clients with
        // different window sizes do not take turns resizing it.
        assert!(!shown_tab_needs_fitting(
            &mut last_shown,
            1,
            size(238, 57),
            window
        ));
        // Switching to a tab of another size fits it; one of the window's
        // size is left alone.
        assert!(shown_tab_needs_fitting(
            &mut last_shown,
            2,
            size(238, 57),
            window
        ));
        assert!(!shown_tab_needs_fitting(&mut last_shown, 3, window, window));
        // A window not sized yet resizes nothing.
        assert!(!shown_tab_needs_fitting(
            &mut last_shown,
            4,
            size(80, 24),
            size(0, 0)
        ));
    }
}
