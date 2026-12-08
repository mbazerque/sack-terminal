use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use app_config::{
    AppConfig, Keybinding, RendererBackend, ShortcutAction, ThemeId, ThemePalette,
    MAX_GIT_PANEL_HEIGHT, MIN_GIT_PANEL_HEIGHT, MIN_SIDEBAR_WIDTH,
};
use egui::{
    Color32, Context, CursorIcon, Event, FontFamily, FontId, Key, Margin, Pos2, Rect, Sense,
    Stroke, Vec2,
};
use project_tree::{
    read_git_info, scan_workspace_with_git, FileNode, GitInfo, GitStatus, WorkspaceWatcher,
};
use term_core::{Cell, Color, GridPos, SessionId, TerminalSession};

mod usage;
use usage::{render_usage_tab, SessionUsageRow, UsageTracker, UsageUiAction};

const TITLEBAR_HEIGHT: f32 = 38.0;
const PANE_HEADER_HEIGHT: f32 = 22.0;
const TREE_ROW_HEIGHT: f32 = 21.0;
const TREE_INDENT_PX: f32 = 14.0;
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
const ALIVE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const REPO_URL: &str = "https://github.com/mbazerque/sack-terminal";
const REPO_DISPLAY: &str = "github.com/mbazerque/sack-terminal";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiColors {
    pub terminal_bg: Color32,
    pub sidebar_bg: Color32,
    pub border: Color32,
    pub header_text: Color32,
    pub file_text: Color32,
    pub ignored_text: Color32,
    pub muted_text: Color32,
    pub accent: Color32,
    pub git_modified: Color32,
    pub git_branch: Color32,
    pub tab_active_bg: Color32,
    pub row_hover_bg: Color32,
}

impl UiColors {
    pub fn from_palette(palette: &ThemePalette) -> Self {
        let to_c32 = |rgb: [u8; 3]| Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
        let t_bg = palette.terminal_bg_rgb();
        let s_bg = palette.sidebar_bg_rgb();
        let border = palette.border_color_rgb();
        let header = palette.text_main_rgb();
        let muted = palette.text_muted_rgb();
        let accent = palette.accent_color_rgb();

        let tab_active = [
            t_bg[0].saturating_add(7),
            t_bg[1].saturating_add(8),
            t_bg[2].saturating_add(9),
        ];
        let row_hover = [
            s_bg[0].saturating_add(8),
            s_bg[1].saturating_add(9),
            s_bg[2].saturating_add(10),
        ];

        Self {
            terminal_bg: to_c32(t_bg),
            sidebar_bg: to_c32(s_bg),
            border: to_c32(border),
            header_text: to_c32(header),
            file_text: to_c32(palette.ansi_rgb(7)),
            ignored_text: to_c32(palette.ansi_rgb(8)),
            muted_text: to_c32(muted),
            accent: to_c32(accent),
            git_modified: to_c32(palette.ansi_rgb(3)),
            git_branch: to_c32(palette.ansi_rgb(6)),
            tab_active_bg: to_c32(tab_active),
            row_hover_bg: to_c32(row_hover),
        }
    }
}

enum TreeAction {
    ToggleDir(PathBuf),
    SelectFile(String),
}

trait UiClipExt {
    fn with_clip_rect<R>(
        &mut self,
        clip_rect: Rect,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R;
}

impl UiClipExt for egui::Ui {
    fn with_clip_rect<R>(
        &mut self,
        clip_rect: Rect,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> R {
        let clipped = clip_rect.intersect(self.clip_rect());
        let mut child_ui = self.new_child(egui::UiBuilder::new().max_rect(clip_rect));
        child_ui.set_clip_rect(clipped);
        add_contents(&mut child_ui)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    Vertical,   // Left & Right
    Horizontal, // Top & Bottom
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(pub u64);

pub struct TerminalPane {
    pub id: PaneId,
    pub session: TerminalSession,
    pub scroll_offset: usize,
    pub selection: Option<(GridPos, GridPos)>,
    pub drag_origin: Option<GridPos>,
    pub last_alive: bool,
    pub last_alive_check: Instant,
    pub initial_resize_done: bool,
    pub applied_pty_size: (u16, u16),
    pub pending_pty_resize: Option<((u16, u16), Instant)>,
    pub detected_agent: Option<String>,
}

impl TerminalPane {
    pub fn new(id: PaneId, session: TerminalSession, rows: u16, cols: u16) -> Self {
        Self {
            id,
            session,
            scroll_offset: 0,
            selection: None,
            drag_origin: None,
            last_alive: true,
            last_alive_check: Instant::now(),
            initial_resize_done: false,
            applied_pty_size: (rows, cols),
            pending_pty_resize: None,
            detected_agent: None,
        }
    }

    pub fn close(&mut self) {
        let _ = self.session.close();
    }
}

pub enum PaneNode {
    Leaf(TerminalPane),
    Split {
        direction: SplitDirection,
        ratio: f32,
        first: Box<PaneNode>,
        second: Box<PaneNode>,
    },
    Placeholder,
}

impl PaneNode {
    pub fn leaf_count(&self) -> usize {
        match self {
            PaneNode::Leaf(_) => 1,
            PaneNode::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
            PaneNode::Placeholder => 0,
        }
    }

    pub fn all_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.collect_pane_ids(&mut ids);
        ids
    }

    fn collect_pane_ids(&self, out: &mut Vec<PaneId>) {
        match self {
            PaneNode::Leaf(pane) => out.push(pane.id),
            PaneNode::Split { first, second, .. } => {
                first.collect_pane_ids(out);
                second.collect_pane_ids(out);
            }
            PaneNode::Placeholder => {}
        }
    }

    pub fn find_pane(&self, id: PaneId) -> Option<&TerminalPane> {
        match self {
            PaneNode::Leaf(pane) => {
                if pane.id == id {
                    Some(pane)
                } else {
                    None
                }
            }
            PaneNode::Split { first, second, .. } => {
                first.find_pane(id).or_else(|| second.find_pane(id))
            }
            PaneNode::Placeholder => None,
        }
    }

    pub fn find_pane_mut(&mut self, id: PaneId) -> Option<&mut TerminalPane> {
        match self {
            PaneNode::Leaf(pane) => {
                if pane.id == id {
                    Some(pane)
                } else {
                    None
                }
            }
            PaneNode::Split { first, second, .. } => {
                if let Some(p) = first.find_pane_mut(id) {
                    Some(p)
                } else {
                    second.find_pane_mut(id)
                }
            }
            PaneNode::Placeholder => None,
        }
    }

    pub fn for_each_pane_mut<F>(&mut self, f: &mut F)
    where
        F: FnMut(&mut TerminalPane),
    {
        match self {
            PaneNode::Leaf(pane) => f(pane),
            PaneNode::Split { first, second, .. } => {
                first.for_each_pane_mut(f);
                second.for_each_pane_mut(f);
            }
            PaneNode::Placeholder => {}
        }
    }

    pub fn first_pane_id(&self) -> Option<PaneId> {
        match self {
            PaneNode::Leaf(pane) => Some(pane.id),
            PaneNode::Split { first, .. } => first.first_pane_id(),
            PaneNode::Placeholder => None,
        }
    }

    pub fn split_at(
        &mut self,
        target_id: PaneId,
        direction: SplitDirection,
        new_pane: &mut Option<TerminalPane>,
    ) -> bool {
        if let PaneNode::Leaf(ref pane) = self {
            if pane.id == target_id {
                if let Some(pane_to_insert) = new_pane.take() {
                    let current = std::mem::replace(self, PaneNode::Placeholder);
                    *self = PaneNode::Split {
                        direction,
                        ratio: 0.5,
                        first: Box::new(current),
                        second: Box::new(PaneNode::Leaf(pane_to_insert)),
                    };
                    return true;
                }
            }
            return false;
        }

        match self {
            PaneNode::Split { first, second, .. } => {
                if first.split_at(target_id, direction, new_pane) {
                    true
                } else {
                    second.split_at(target_id, direction, new_pane)
                }
            }
            _ => false,
        }
    }

    pub fn remove_pane(&mut self, target_id: PaneId) -> Option<TerminalPane> {
        let mut replace_with = None;
        let mut extracted_pane = None;

        if let PaneNode::Split { first, second, .. } = self {
            let first_matches = matches!(&**first, PaneNode::Leaf(p) if p.id == target_id);
            let second_matches = matches!(&**second, PaneNode::Leaf(p) if p.id == target_id);
            if first_matches {
                let old_first = std::mem::replace(&mut **first, PaneNode::Placeholder);
                if let PaneNode::Leaf(p) = old_first {
                    extracted_pane = Some(p);
                }
                let second_node = std::mem::replace(&mut **second, PaneNode::Placeholder);
                replace_with = Some(second_node);
            } else if second_matches {
                let old_second = std::mem::replace(&mut **second, PaneNode::Placeholder);
                if let PaneNode::Leaf(p) = old_second {
                    extracted_pane = Some(p);
                }
                let first_node = std::mem::replace(&mut **first, PaneNode::Placeholder);
                replace_with = Some(first_node);
            }
        }

        if let Some(new_node) = replace_with {
            *self = new_node;
            return extracted_pane;
        }

        match self {
            PaneNode::Split { first, second, .. } => {
                if let Some(p) = first.remove_pane(target_id) {
                    Some(p)
                } else {
                    second.remove_pane(target_id)
                }
            }
            _ => None,
        }
    }

    pub fn compute_layout(&self, rect: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            PaneNode::Leaf(pane) => {
                out.push((pane.id, rect));
            }
            PaneNode::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                let divider_thickness = 1.0;
                match direction {
                    SplitDirection::Vertical => {
                        let total_w = (rect.width() - divider_thickness).max(2.0);
                        let w1 = (total_w * ratio).round().clamp(10.0, total_w - 10.0);
                        let w2 = (total_w - w1).max(10.0);

                        let rect1 = Rect::from_min_size(rect.min, Vec2::new(w1, rect.height()));
                        let rect2 = Rect::from_min_size(
                            Pos2::new(rect.min.x + w1 + divider_thickness, rect.min.y),
                            Vec2::new(w2, rect.height()),
                        );

                        first.compute_layout(rect1, out);
                        second.compute_layout(rect2, out);
                    }
                    SplitDirection::Horizontal => {
                        let total_h = (rect.height() - divider_thickness).max(2.0);
                        let h1 = (total_h * ratio).round().clamp(10.0, total_h - 10.0);
                        let h2 = (total_h - h1).max(10.0);

                        let rect1 = Rect::from_min_size(rect.min, Vec2::new(rect.width(), h1));
                        let rect2 = Rect::from_min_size(
                            Pos2::new(rect.min.x, rect.min.y + h1 + divider_thickness),
                            Vec2::new(rect.width(), h2),
                        );

                        first.compute_layout(rect1, out);
                        second.compute_layout(rect2, out);
                    }
                }
            }
            PaneNode::Placeholder => {}
        }
    }

    pub fn draw_dividers(&self, rect: Rect, painter: &egui::Painter, stroke_color: Color32) {
        if let PaneNode::Split {
            direction,
            ratio,
            first,
            second,
        } = self
        {
            let divider_thickness = 1.0;
            let stroke = Stroke::new(divider_thickness, stroke_color);
            match direction {
                SplitDirection::Vertical => {
                    let total_w = (rect.width() - divider_thickness).max(2.0);
                    let w1 = (total_w * ratio).round().clamp(10.0, total_w - 10.0);
                    let w2 = (total_w - w1).max(10.0);

                    let div_x = rect.min.x + w1 + 0.5;
                    painter.line_segment(
                        [Pos2::new(div_x, rect.min.y), Pos2::new(div_x, rect.max.y)],
                        stroke,
                    );

                    let rect1 = Rect::from_min_size(rect.min, Vec2::new(w1, rect.height()));
                    let rect2 = Rect::from_min_size(
                        Pos2::new(rect.min.x + w1 + divider_thickness, rect.min.y),
                        Vec2::new(w2, rect.height()),
                    );
                    first.draw_dividers(rect1, painter, stroke_color);
                    second.draw_dividers(rect2, painter, stroke_color);
                }
                SplitDirection::Horizontal => {
                    let total_h = (rect.height() - divider_thickness).max(2.0);
                    let h1 = (total_h * ratio).round().clamp(10.0, total_h - 10.0);
                    let h2 = (total_h - h1).max(10.0);

                    let div_y = rect.min.y + h1 + 0.5;
                    painter.line_segment(
                        [Pos2::new(rect.min.x, div_y), Pos2::new(rect.max.x, div_y)],
                        stroke,
                    );

                    let rect1 = Rect::from_min_size(rect.min, Vec2::new(rect.width(), h1));
                    let rect2 = Rect::from_min_size(
                        Pos2::new(rect.min.x, rect.min.y + h1 + divider_thickness),
                        Vec2::new(rect.width(), h2),
                    );
                    first.draw_dividers(rect1, painter, stroke_color);
                    second.draw_dividers(rect2, painter, stroke_color);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabDotColor {
    Coral,
    Green,
    Amber,
    Blue,
    Violet,
}

impl TabDotColor {
    const ALL: [Option<Self>; 6] = [
        None,
        Some(Self::Coral),
        Some(Self::Green),
        Some(Self::Amber),
        Some(Self::Blue),
        Some(Self::Violet),
    ];

    fn color32(self) -> Color32 {
        match self {
            Self::Coral => Color32::from_rgb(0xE8, 0x7A, 0x7A),
            Self::Green => Color32::from_rgb(0x4E, 0xC9, 0x94),
            Self::Amber => Color32::from_rgb(0xE5, 0xB5, 0x67),
            Self::Blue => Color32::from_rgb(0x6C, 0xA6, 0xEA),
            Self::Violet => Color32::from_rgb(0xB3, 0x88, 0xEB),
        }
    }
}

enum TabKind {
    Terminal {
        root_pane: PaneNode,
        focused_pane_id: PaneId,
    },
    Usage,
}

struct TabEntry {
    num: u64,
    custom_title: Option<String>,
    pinned: bool,
    dot_color: Option<TabDotColor>,
    kind: TabKind,
}

impl TabEntry {
    fn new(num: u64, initial_pane: TerminalPane) -> Self {
        let focused_pane_id = initial_pane.id;
        Self {
            num,
            custom_title: None,
            pinned: false,
            dot_color: None,
            kind: TabKind::Terminal {
                root_pane: PaneNode::Leaf(initial_pane),
                focused_pane_id,
            },
        }
    }

    fn new_usage(num: u64) -> Self {
        Self {
            num,
            custom_title: None,
            pinned: false,
            dot_color: None,
            kind: TabKind::Usage,
        }
    }

    fn is_usage(&self) -> bool {
        matches!(self.kind, TabKind::Usage)
    }

    fn pane_count(&self) -> usize {
        match &self.kind {
            TabKind::Terminal { root_pane, .. } => root_pane.leaf_count(),
            TabKind::Usage => 0,
        }
    }

    fn display_title(&self) -> String {
        if let Some(ref custom) = self.custom_title {
            return custom.clone();
        }
        if self.is_usage() {
            return String::from("Usage");
        }
        let primary_agent = self
            .primary_pane()
            .and_then(|p| p.detected_agent.clone());

        if let Some(ref agent) = primary_agent {
            format!("{agent} {}", self.num)
        } else {
            format!("Terminal {}", self.num)
        }
    }

    fn primary_pane(&self) -> Option<&TerminalPane> {
        match &self.kind {
            TabKind::Terminal { root_pane, .. } => root_pane
                .first_pane_id()
                .and_then(|id| root_pane.find_pane(id)),
            TabKind::Usage => None,
        }
    }

    fn focused_pane(&self) -> Option<&TerminalPane> {
        match &self.kind {
            TabKind::Terminal {
                root_pane,
                focused_pane_id,
            } => root_pane.find_pane(*focused_pane_id).or_else(|| {
                root_pane
                    .first_pane_id()
                    .and_then(|id| root_pane.find_pane(id))
            }),
            TabKind::Usage => None,
        }
    }

    fn focused_pane_mut(&mut self) -> Option<&mut TerminalPane> {
        match &mut self.kind {
            TabKind::Terminal {
                root_pane,
                focused_pane_id,
            } => {
                if root_pane.find_pane(*focused_pane_id).is_none() {
                    if let Some(first_id) = root_pane.first_pane_id() {
                        *focused_pane_id = first_id;
                    }
                }
                root_pane.find_pane_mut(*focused_pane_id)
            }
            TabKind::Usage => None,
        }
    }

    fn focused_pane_id(&self) -> Option<PaneId> {
        match &self.kind {
            TabKind::Terminal {
                root_pane,
                focused_pane_id,
            } => {
                if root_pane.find_pane(*focused_pane_id).is_some() {
                    Some(*focused_pane_id)
                } else {
                    root_pane.first_pane_id()
                }
            }
            TabKind::Usage => None,
        }
    }

    fn set_focused_pane_id(&mut self, pane_id: PaneId) {
        if let TabKind::Terminal {
            focused_pane_id, ..
        } = &mut self.kind
        {
            *focused_pane_id = pane_id;
        }
    }

    fn all_pane_ids(&self) -> Vec<PaneId> {
        match &self.kind {
            TabKind::Terminal { root_pane, .. } => root_pane.all_pane_ids(),
            TabKind::Usage => Vec::new(),
        }
    }

    fn for_each_pane_mut(&mut self, f: &mut impl FnMut(&mut TerminalPane)) {
        if let TabKind::Terminal { root_pane, .. } = &mut self.kind {
            root_pane.for_each_pane_mut(f);
        }
    }

    fn cycle_focused_pane(&mut self, next: bool) {
        let TabKind::Terminal {
            root_pane,
            focused_pane_id,
        } = &mut self.kind
        else {
            return;
        };
        let ids = root_pane.all_pane_ids();
        if ids.is_empty() {
            return;
        }
        if let Some(idx) = ids.iter().position(|id| *id == *focused_pane_id) {
            let new_idx = if next {
                (idx + 1) % ids.len()
            } else if idx == 0 {
                ids.len() - 1
            } else {
                idx - 1
            };
            if let Some(&new_id) = ids.get(new_idx) {
                *focused_pane_id = new_id;
            }
        } else if let Some(&first) = ids.first() {
            *focused_pane_id = first;
        }
    }

    fn close_all_sessions(&mut self) {
        self.for_each_pane_mut(&mut |p| {
            p.close();
        });
    }

    fn close_pane(&mut self, target_id: PaneId) -> bool {
        let TabKind::Terminal {
            root_pane,
            focused_pane_id,
        } = &mut self.kind
        else {
            return false;
        };
        if root_pane.leaf_count() <= 1 {
            return false;
        }
        if let Some(mut pane) = root_pane.remove_pane(target_id) {
            pane.close();
            if *focused_pane_id == target_id || root_pane.find_pane(*focused_pane_id).is_none() {
                if let Some(first_id) = root_pane.first_pane_id() {
                    *focused_pane_id = first_id;
                }
            }
            true
        } else {
            false
        }
    }

    fn has_active_agent(&self) -> bool {
        let TabKind::Terminal { root_pane, .. } = &self.kind else {
            return false;
        };
        for id in root_pane.all_pane_ids() {
            if let Some(pane) = root_pane.find_pane(id) {
                if pane.detected_agent.is_some() {
                    return true;
                }
            }
        }
        false
    }

    fn any_alive(&self) -> bool {
        let TabKind::Terminal { root_pane, .. } = &self.kind else {
            return true;
        };
        for id in root_pane.all_pane_ids() {
            if let Some(pane) = root_pane.find_pane(id) {
                if pane.last_alive {
                    return true;
                }
            }
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Theme,
    Shortcuts,
}

struct TabContextMenu {
    tab_idx: usize,
    pos: Pos2,
    just_opened: bool,
}

struct TitlebarMenu {
    anchor_rect: Rect,
    just_opened: bool,
}

#[derive(Clone, Copy)]
enum TitlebarMenuAction {
    NewTab,
    OpenUsage,
    OpenSettings,
    About,
}

#[derive(Clone, Copy)]
enum TabContextAction {
    SplitRight,
    SplitDown,
    MoveToSplitRight,
    MoveToSplitDown,
    Rename,
    Duplicate,
    TogglePin,
    MoveLeft,
    MoveRight,
    Close,
    CloseOthers,
    CloseToRight,
    SetDotColor(Option<TabDotColor>),
}

struct PaneContextMenu {
    tab_idx: usize,
    pane_id: PaneId,
    pos: Pos2,
    just_opened: bool,
}

#[derive(Clone, Copy)]
enum PaneContextAction {
    Copy,
    Paste,
    SplitRight,
    SplitDown,
    ClosePane,
    ClearTerminal,
}

pub struct SackTerminalApp {
    config: AppConfig,
    cached_colors: UiColors,
    cwd: PathBuf,
    tree_nodes: Vec<FileNode>,
    expanded_dirs: HashSet<PathBuf>,
    git_info: GitInfo,
    watcher: Option<WorkspaceWatcher>,
    initial_load_rx: Option<std::sync::mpsc::Receiver<(GitInfo, Vec<FileNode>, Option<WorkspaceWatcher>)>>,
    tabs: Vec<TabEntry>,
    active_tab: usize,
    editing_tab: Option<(usize, String, bool)>,
    tab_context_menu: Option<TabContextMenu>,
    pane_context_menu: Option<PaneContextMenu>,
    titlebar_menu: Option<TitlebarMenu>,
    sidebar_open: bool,
    settings_open: bool,
    about_open: bool,
    settings_section: SettingsSection,
    listening_shortcut: Option<ShortcutAction>,
    shortcut_notice: Option<String>,
    usage_tracker: UsageTracker,
    next_session_num: u64,
    last_canvas_size: (u16, u16),
    last_error: Option<String>,
}

impl SackTerminalApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: AppConfig) -> Result<Self> {
        let cached_colors = UiColors::from_palette(&config.theme);
        Self::configure_visuals(&cc.egui_ctx, &config.theme);

        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

        let (init_tx, init_rx) = std::sync::mpsc::channel();
        let bg_cwd = cwd.clone();
        let repaint_ctx = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            let mut git_info = read_git_info(&bg_cwd);
            let tree_nodes = scan_workspace_with_git(&bg_cwd, &mut git_info).unwrap_or_default();
            let watcher_repaint = repaint_ctx.clone();
            let watcher_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                watcher_repaint.request_repaint();
            });
            let watcher = WorkspaceWatcher::new(&bg_cwd, Some(watcher_cb)).ok();
            let _ = init_tx.send((git_info, tree_nodes, watcher));
            repaint_ctx.request_repaint();
        });

        let initial_size = (36, 115);

        let mut app = Self {
            config,
            cached_colors,
            cwd,
            tree_nodes: Vec::new(),
            expanded_dirs: HashSet::new(),
            git_info: GitInfo::default(),
            watcher: None,
            initial_load_rx: Some(init_rx),
            tabs: Vec::new(),
            active_tab: 0,
            editing_tab: None,
            tab_context_menu: None,
            pane_context_menu: None,
            titlebar_menu: None,
            sidebar_open: true,
            settings_open: false,
            about_open: false,
            settings_section: SettingsSection::Theme,
            listening_shortcut: None,
            shortcut_notice: None,
            usage_tracker: UsageTracker::new(),
            next_session_num: 1,
            last_canvas_size: initial_size,
            last_error: None,
        };

        app.spawn_tab(&cc.egui_ctx, initial_size.0, initial_size.1)?;
        Ok(app)
    }

    fn seed_default_expanded(nodes: &[FileNode], expanded: &mut HashSet<PathBuf>) {
        for node in nodes {
            if node.is_dir && !node.is_ignored && !FileNode::is_heavy_dir_name(&node.name) {
                if node.name == "src" || node.name == "crates" {
                    expanded.insert(node.path.clone());
                }
            }
        }
    }

    fn refresh_workspace(&mut self) {
        self.git_info = read_git_info(&self.cwd);
        match scan_workspace_with_git(&self.cwd, &mut self.git_info) {
            Ok(nodes) => {
                self.tree_nodes = nodes;
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    fn configure_visuals(ctx: &Context, palette: &ThemePalette) {
        let colors = UiColors::from_palette(palette);
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = colors.terminal_bg;
        visuals.window_fill = colors.terminal_bg;
        visuals.extreme_bg_color = colors.sidebar_bg;
        visuals.widgets.noninteractive.bg_fill = colors.terminal_bg;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, colors.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, colors.header_text);
        visuals.widgets.inactive.bg_fill = colors.sidebar_bg;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, colors.border);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, colors.header_text);
        visuals.widgets.hovered.bg_fill = colors.tab_active_bg;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, colors.border);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, colors.header_text);
        visuals.widgets.active.bg_fill = colors.tab_active_bg;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, colors.border);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, colors.header_text);
        ctx.set_visuals(visuals);
    }

    fn change_theme(&mut self, ctx: &Context, theme_id: ThemeId) {
        if let Err(err) = self.config.set_theme(theme_id) {
            self.last_error = Some(err.to_string());
        }
        self.cached_colors = UiColors::from_palette(&self.config.theme);
        Self::configure_visuals(ctx, &self.config.theme);
        ctx.request_repaint();
    }

    fn spawn_tab(&mut self, ctx: &Context, rows: u16, cols: u16) -> Result<()> {
        let num = self.next_session_num;
        self.next_session_num += 1;

        let repaint_ctx = ctx.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            repaint_ctx.request_repaint();
        });

        let session = TerminalSession::spawn(
            SessionId(num),
            &self.config.default_shell,
            &self.cwd,
            rows,
            cols,
            Some(notify),
        )?;

        let pane = TerminalPane::new(PaneId(num), session, rows, cols);
        self.tabs.push(TabEntry::new(num, pane));
        self.active_tab = self.tabs.len().saturating_sub(1);
        Ok(())
    }

    fn open_or_focus_usage_tab(&mut self, ctx: &Context) {
        if let Some(existing_idx) = self.tabs.iter().position(|t| t.is_usage()) {
            self.active_tab = existing_idx;
            ctx.request_repaint();
            return;
        }
        let num = self.next_session_num;
        self.next_session_num += 1;
        self.tabs.push(TabEntry::new_usage(num));
        self.active_tab = self.tabs.len().saturating_sub(1);
        ctx.request_repaint();
    }

    fn split_active_pane(&mut self, ctx: &Context, direction: SplitDirection) -> Result<()> {
        let Some(tab) = self.tabs.get_mut(self.active_tab) else {
            return Ok(());
        };
        let TabKind::Terminal {
            root_pane,
            focused_pane_id,
        } = &mut tab.kind
        else {
            return Ok(());
        };

        let target_id = if root_pane.find_pane(*focused_pane_id).is_some() {
            *focused_pane_id
        } else if let Some(first_id) = root_pane.first_pane_id() {
            *focused_pane_id = first_id;
            first_id
        } else {
            return Ok(());
        };
        let new_pane_id = PaneId(self.next_session_num);
        self.next_session_num += 1;

        let repaint_ctx = ctx.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            repaint_ctx.request_repaint();
        });

        let (base_rows, base_cols) = root_pane
            .find_pane(target_id)
            .map(|p| p.applied_pty_size)
            .unwrap_or(self.last_canvas_size);
        let (rows, cols) = match direction {
            SplitDirection::Vertical => (base_rows.max(2), (base_cols / 2).max(10)),
            SplitDirection::Horizontal => ((base_rows / 2).max(2), base_cols.max(10)),
        };
        let session = TerminalSession::spawn(
            SessionId(new_pane_id.0),
            &self.config.default_shell,
            &self.cwd,
            rows,
            cols,
            Some(notify),
        )?;

        let new_pane = TerminalPane::new(new_pane_id, session, rows, cols);
        let mut pane_opt = Some(new_pane);
        if root_pane.split_at(target_id, direction, &mut pane_opt) {
            *focused_pane_id = new_pane_id;
        }
        ctx.request_repaint();
        Ok(())
    }

    fn dock_tab_into_active_split(
        &mut self,
        ctx: &Context,
        source_idx: usize,
        direction: SplitDirection,
    ) {
        let active_idx = self.active_tab;
        if source_idx == active_idx
            || source_idx >= self.tabs.len()
            || active_idx >= self.tabs.len()
        {
            return;
        }

        let is_single_terminal_source = matches!(
            &self.tabs[source_idx].kind,
            TabKind::Terminal {
                root_pane: PaneNode::Leaf(_),
                ..
            }
        );
        if !is_single_terminal_source {
            return;
        }

        let target_pane_id = match &self.tabs[active_idx].kind {
            TabKind::Terminal {
                root_pane,
                focused_pane_id,
            } => {
                if root_pane.find_pane(*focused_pane_id).is_some() {
                    Some(*focused_pane_id)
                } else {
                    root_pane.first_pane_id()
                }
            }
            TabKind::Usage => None,
        };
        let Some(target_id) = target_pane_id else {
            return;
        };

        let source_tab = self.tabs.remove(source_idx);
        if source_idx < active_idx {
            self.active_tab = active_idx - 1;
        } else {
            self.active_tab = active_idx;
        }
        self.editing_tab = None;
        self.tab_context_menu = None;
        self.pane_context_menu = None;

        let TabKind::Terminal {
            root_pane: PaneNode::Leaf(mut moved_pane),
            ..
        } = source_tab.kind
        else {
            return;
        };

        moved_pane.initial_resize_done = false;
        moved_pane.pending_pty_resize = None;
        let moved_id = moved_pane.id;
        let mut pane_opt = Some(moved_pane);

        if let Some(dest_tab) = self.tabs.get_mut(self.active_tab) {
            if let TabKind::Terminal {
                root_pane,
                focused_pane_id,
            } = &mut dest_tab.kind
            {
                if root_pane.split_at(target_id, direction, &mut pane_opt) {
                    *focused_pane_id = moved_id;
                }
            }
        }
        if let Some(mut unplaced) = pane_opt {
            self.usage_tracker.on_pane_closed(unplaced.id);
            unplaced.close();
        }
        ctx.request_repaint();
    }

    fn close_tab(&mut self, ctx: &Context, index: usize) {
        if index < self.tabs.len() {
            let mut tab = self.tabs.remove(index);
            for pane_id in tab.all_pane_ids() {
                self.usage_tracker.on_pane_closed(pane_id);
            }
            tab.close_all_sessions();
            self.editing_tab = None;
            self.tab_context_menu = None;
            self.pane_context_menu = None;
            if self.tabs.is_empty() {
                let (rows, cols) = self.last_canvas_size;
                if let Err(err) = self.spawn_tab(ctx, rows, cols) {
                    self.last_error = Some(err.to_string());
                }
                self.active_tab = 0;
            } else if index < self.active_tab {
                self.active_tab -= 1;
            } else if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
            ctx.request_repaint();
        }
    }

    fn pinned_tab_count(&self) -> usize {
        self.tabs.iter().filter(|t| t.pinned).count()
    }

    fn start_rename_tab(&mut self, ctx: &Context, idx: usize) {
        let Some(tab) = self.tabs.get(idx) else {
            return;
        };
        let current_name = tab
            .custom_title
            .clone()
            .unwrap_or_else(|| tab.display_title());
        self.active_tab = idx;
        self.editing_tab = Some((idx, current_name, true));
        ctx.request_repaint();
    }

    fn toggle_pin_tab(&mut self, ctx: &Context, idx: usize) {
        let Some(was_pinned) = self.tabs.get(idx).map(|t| t.pinned) else {
            return;
        };
        let active_num = self.tabs.get(self.active_tab).map(|t| t.num);

        let mut tab = self.tabs.remove(idx);
        tab.pinned = !was_pinned;

        let target_idx = self.pinned_tab_count();
        self.tabs.insert(target_idx, tab);

        if let Some(num) = active_num {
            if let Some(new_active) = self.tabs.iter().position(|t| t.num == num) {
                self.active_tab = new_active;
            }
        }
        self.editing_tab = None;
        ctx.request_repaint();
    }

    fn duplicate_tab(&mut self, ctx: &Context, source_idx: usize) -> Result<()> {
        let Some(source) = self.tabs.get(source_idx) else {
            return Ok(());
        };
        if source.is_usage() {
            return Ok(());
        }
        let source_pinned = source.pinned;
        let (rows, cols) = self.last_canvas_size;
        let num = self.next_session_num;
        self.next_session_num += 1;

        let repaint_ctx = ctx.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            repaint_ctx.request_repaint();
        });

        let session = TerminalSession::spawn(
            SessionId(num),
            &self.config.default_shell,
            &self.cwd,
            rows,
            cols,
            Some(notify),
        )?;

        let pane = TerminalPane::new(PaneId(num), session, rows, cols);
        let insert_idx = if source_pinned {
            self.pinned_tab_count()
        } else {
            (source_idx + 1).min(self.tabs.len())
        };
        self.tabs.insert(insert_idx, TabEntry::new(num, pane));
        self.active_tab = insert_idx;
        self.editing_tab = None;
        ctx.request_repaint();
        Ok(())
    }

    fn move_tab(&mut self, ctx: &Context, idx: usize, delta: isize) {
        let Some(target_idx) = idx.checked_add_signed(delta) else {
            return;
        };
        if idx >= self.tabs.len() || target_idx >= self.tabs.len() || idx == target_idx {
            return;
        }
        if self.tabs[idx].pinned != self.tabs[target_idx].pinned {
            return;
        }
        self.tabs.swap(idx, target_idx);
        if self.active_tab == idx {
            self.active_tab = target_idx;
        } else if self.active_tab == target_idx {
            self.active_tab = idx;
        }
        self.editing_tab = None;
        ctx.request_repaint();
    }

    fn close_other_tabs(&mut self, ctx: &Context, keep_idx: usize) {
        let Some(keep_num) = self.tabs.get(keep_idx).map(|t| t.num) else {
            return;
        };
        for i in (0..self.tabs.len()).rev() {
            if i == keep_idx || self.tabs[i].pinned {
                continue;
            }
            let mut tab = self.tabs.remove(i);
            for pane_id in tab.all_pane_ids() {
                self.usage_tracker.on_pane_closed(pane_id);
            }
            tab.close_all_sessions();
        }
        self.editing_tab = None;
        self.tab_context_menu = None;
        self.pane_context_menu = None;
        self.active_tab = self
            .tabs
            .iter()
            .position(|t| t.num == keep_num)
            .unwrap_or(0);
        ctx.request_repaint();
    }

    fn close_tabs_to_right(&mut self, ctx: &Context, pivot_idx: usize) {
        if pivot_idx + 1 >= self.tabs.len() {
            return;
        }
        let active_num = self.tabs.get(self.active_tab).map(|t| t.num);
        for i in (pivot_idx + 1..self.tabs.len()).rev() {
            if self.tabs[i].pinned {
                continue;
            }
            let mut tab = self.tabs.remove(i);
            for pane_id in tab.all_pane_ids() {
                self.usage_tracker.on_pane_closed(pane_id);
            }
            tab.close_all_sessions();
        }
        self.editing_tab = None;
        self.tab_context_menu = None;
        self.pane_context_menu = None;
        self.active_tab = active_num
            .and_then(|num| self.tabs.iter().position(|t| t.num == num))
            .unwrap_or_else(|| pivot_idx.min(self.tabs.len().saturating_sub(1)));
        ctx.request_repaint();
    }

    fn close_pane_or_tab(&mut self, ctx: &Context, tab_idx: usize, pane_id: PaneId) {
        if let Some(tab) = self.tabs.get_mut(tab_idx) {
            if tab.pane_count() > 1 {
                if tab.close_pane(pane_id) {
                    self.usage_tracker.on_pane_closed(pane_id);
                    self.pane_context_menu = None;
                    ctx.request_repaint();
                }
                return;
            }
        }
        self.close_tab(ctx, tab_idx);
    }

    fn send_refresh_usage_to_agy(&mut self, ctx: &Context) {
        let mut target_label: Option<String> = None;
        let mut write_err: Option<String> = None;
        for tab in &mut self.tabs {
            let tab_num = tab.num;
            let mut sent = false;
            tab.for_each_pane_mut(&mut |pane| {
                if sent || !pane.last_alive {
                    return;
                }
                let is_agy = pane
                    .detected_agent
                    .as_deref()
                    .map(|a| {
                        let lower = a.to_ascii_lowercase();
                        lower.contains("agy") || lower.contains("antigravity")
                    })
                    .unwrap_or(false);
                if is_agy {
                    if let Err(err) = pane.session.write_bytes(b"/usage\r") {
                        write_err = Some(err.to_string());
                    } else {
                        let name = pane
                            .detected_agent
                            .clone()
                            .unwrap_or_else(|| String::from("agy"));
                        target_label = Some(format!("{name} {tab_num}"));
                        sent = true;
                    }
                }
            });
            if sent {
                break;
            }
        }

        if let Some(err) = write_err {
            self.last_error = Some(err);
        }
        if let Some(label) = target_label {
            self.usage_tracker
                .set_notice(format!("Enviado /usage a {label}…"));
        } else {
            self.usage_tracker
                .set_notice(String::from("No hay ninguna sesión activa con agy"));
        }
        ctx.request_repaint();
    }

    fn send_path_to_active_terminal(&mut self, ctx: &Context, rel_path: &str) {
        ctx.copy_text(rel_path.to_string());
        let formatted = if rel_path.contains(' ') {
            format!("\"{rel_path}\" ")
        } else {
            format!("{rel_path} ")
        };

        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if let Some(pane) = tab.focused_pane_mut() {
                pane.scroll_offset = 0;
                pane.session.scroll_to_bottom();
                self.usage_tracker.record_pasted_text(pane.id, &formatted);
                if let Err(err) = pane.session.paste_text(&formatted) {
                    self.last_error = Some(err.to_string());
                }
                ctx.request_repaint();
            }
        }
    }

    fn egui_key_to_config_name(key: Key) -> Option<&'static str> {
        match key {
            Key::A => Some("A"),
            Key::B => Some("B"),
            Key::C => Some("C"),
            Key::D => Some("D"),
            Key::E => Some("E"),
            Key::F => Some("F"),
            Key::G => Some("G"),
            Key::H => Some("H"),
            Key::I => Some("I"),
            Key::J => Some("J"),
            Key::K => Some("K"),
            Key::L => Some("L"),
            Key::M => Some("M"),
            Key::N => Some("N"),
            Key::O => Some("O"),
            Key::P => Some("P"),
            Key::Q => Some("Q"),
            Key::R => Some("R"),
            Key::S => Some("S"),
            Key::T => Some("T"),
            Key::U => Some("U"),
            Key::V => Some("V"),
            Key::W => Some("W"),
            Key::X => Some("X"),
            Key::Y => Some("Y"),
            Key::Z => Some("Z"),
            Key::Num0 => Some("0"),
            Key::Num1 => Some("1"),
            Key::Num2 => Some("2"),
            Key::Num3 => Some("3"),
            Key::Num4 => Some("4"),
            Key::Num5 => Some("5"),
            Key::Num6 => Some("6"),
            Key::Num7 => Some("7"),
            Key::Num8 => Some("8"),
            Key::Num9 => Some("9"),
            Key::F1 => Some("F1"),
            Key::F2 => Some("F2"),
            Key::F3 => Some("F3"),
            Key::F4 => Some("F4"),
            Key::F5 => Some("F5"),
            Key::F6 => Some("F6"),
            Key::F7 => Some("F7"),
            Key::F8 => Some("F8"),
            Key::F9 => Some("F9"),
            Key::F10 => Some("F10"),
            Key::F11 => Some("F11"),
            Key::F12 => Some("F12"),
            Key::Comma => Some("Comma"),
            Key::Period => Some("Period"),
            Key::Slash => Some("Slash"),
            Key::Backslash => Some("Backslash"),
            Key::Semicolon => Some("Semicolon"),
            Key::Quote => Some("Quote"),
            Key::Backtick => Some("Backtick"),
            Key::Minus => Some("Minus"),
            Key::Plus | Key::Equals => Some("Equals"),
            Key::OpenBracket => Some("OpenBracket"),
            Key::CloseBracket => Some("CloseBracket"),
            Key::Tab => Some("Tab"),
            Key::Space => Some("Space"),
            Key::Enter => Some("Enter"),
            Key::Backspace => Some("Backspace"),
            Key::Delete => Some("Delete"),
            Key::Insert => Some("Insert"),
            Key::Home => Some("Home"),
            Key::End => Some("End"),
            Key::PageUp => Some("PageUp"),
            Key::PageDown => Some("PageDown"),
            Key::ArrowUp => Some("ArrowUp"),
            Key::ArrowDown => Some("ArrowDown"),
            Key::ArrowLeft => Some("ArrowLeft"),
            Key::ArrowRight => Some("ArrowRight"),
            _ => None,
        }
    }

    fn config_name_to_egui_keys(name: &str) -> &'static [Key] {
        if name.eq_ignore_ascii_case("A") {
            &[Key::A]
        } else if name.eq_ignore_ascii_case("B") {
            &[Key::B]
        } else if name.eq_ignore_ascii_case("C") {
            &[Key::C]
        } else if name.eq_ignore_ascii_case("D") {
            &[Key::D]
        } else if name.eq_ignore_ascii_case("E") {
            &[Key::E]
        } else if name.eq_ignore_ascii_case("F") {
            &[Key::F]
        } else if name.eq_ignore_ascii_case("G") {
            &[Key::G]
        } else if name.eq_ignore_ascii_case("H") {
            &[Key::H]
        } else if name.eq_ignore_ascii_case("I") {
            &[Key::I]
        } else if name.eq_ignore_ascii_case("J") {
            &[Key::J]
        } else if name.eq_ignore_ascii_case("K") {
            &[Key::K]
        } else if name.eq_ignore_ascii_case("L") {
            &[Key::L]
        } else if name.eq_ignore_ascii_case("M") {
            &[Key::M]
        } else if name.eq_ignore_ascii_case("N") {
            &[Key::N]
        } else if name.eq_ignore_ascii_case("O") {
            &[Key::O]
        } else if name.eq_ignore_ascii_case("P") {
            &[Key::P]
        } else if name.eq_ignore_ascii_case("Q") {
            &[Key::Q]
        } else if name.eq_ignore_ascii_case("R") {
            &[Key::R]
        } else if name.eq_ignore_ascii_case("S") {
            &[Key::S]
        } else if name.eq_ignore_ascii_case("T") {
            &[Key::T]
        } else if name.eq_ignore_ascii_case("U") {
            &[Key::U]
        } else if name.eq_ignore_ascii_case("V") {
            &[Key::V]
        } else if name.eq_ignore_ascii_case("W") {
            &[Key::W]
        } else if name.eq_ignore_ascii_case("X") {
            &[Key::X]
        } else if name.eq_ignore_ascii_case("Y") {
            &[Key::Y]
        } else if name.eq_ignore_ascii_case("Z") {
            &[Key::Z]
        } else if name.eq_ignore_ascii_case("0") || name.eq_ignore_ascii_case("Num0") {
            &[Key::Num0]
        } else if name.eq_ignore_ascii_case("1") || name.eq_ignore_ascii_case("Num1") {
            &[Key::Num1]
        } else if name.eq_ignore_ascii_case("2") || name.eq_ignore_ascii_case("Num2") {
            &[Key::Num2]
        } else if name.eq_ignore_ascii_case("3") || name.eq_ignore_ascii_case("Num3") {
            &[Key::Num3]
        } else if name.eq_ignore_ascii_case("4") || name.eq_ignore_ascii_case("Num4") {
            &[Key::Num4]
        } else if name.eq_ignore_ascii_case("5") || name.eq_ignore_ascii_case("Num5") {
            &[Key::Num5]
        } else if name.eq_ignore_ascii_case("6") || name.eq_ignore_ascii_case("Num6") {
            &[Key::Num6]
        } else if name.eq_ignore_ascii_case("7") || name.eq_ignore_ascii_case("Num7") {
            &[Key::Num7]
        } else if name.eq_ignore_ascii_case("8") || name.eq_ignore_ascii_case("Num8") {
            &[Key::Num8]
        } else if name.eq_ignore_ascii_case("9") || name.eq_ignore_ascii_case("Num9") {
            &[Key::Num9]
        } else if name.eq_ignore_ascii_case("F1") {
            &[Key::F1]
        } else if name.eq_ignore_ascii_case("F2") {
            &[Key::F2]
        } else if name.eq_ignore_ascii_case("F3") {
            &[Key::F3]
        } else if name.eq_ignore_ascii_case("F4") {
            &[Key::F4]
        } else if name.eq_ignore_ascii_case("F5") {
            &[Key::F5]
        } else if name.eq_ignore_ascii_case("F6") {
            &[Key::F6]
        } else if name.eq_ignore_ascii_case("F7") {
            &[Key::F7]
        } else if name.eq_ignore_ascii_case("F8") {
            &[Key::F8]
        } else if name.eq_ignore_ascii_case("F9") {
            &[Key::F9]
        } else if name.eq_ignore_ascii_case("F10") {
            &[Key::F10]
        } else if name.eq_ignore_ascii_case("F11") {
            &[Key::F11]
        } else if name.eq_ignore_ascii_case("F12") {
            &[Key::F12]
        } else if name.eq_ignore_ascii_case("Comma") || name == "," {
            &[Key::Comma]
        } else if name.eq_ignore_ascii_case("Period") || name == "." {
            &[Key::Period]
        } else if name.eq_ignore_ascii_case("Slash") || name == "/" {
            &[Key::Slash]
        } else if name.eq_ignore_ascii_case("Backslash") || name == "\\" {
            &[Key::Backslash]
        } else if name.eq_ignore_ascii_case("Semicolon") || name == ";" {
            &[Key::Semicolon]
        } else if name.eq_ignore_ascii_case("Quote") || name == "'" {
            &[Key::Quote]
        } else if name.eq_ignore_ascii_case("Backtick") || name == "`" {
            &[Key::Backtick]
        } else if name.eq_ignore_ascii_case("Minus") || name == "-" {
            &[Key::Minus]
        } else if name.eq_ignore_ascii_case("Equals")
            || name.eq_ignore_ascii_case("Plus")
            || name == "="
            || name == "+"
        {
            &[Key::Equals, Key::Plus]
        } else if name.eq_ignore_ascii_case("OpenBracket") || name == "[" {
            &[Key::OpenBracket]
        } else if name.eq_ignore_ascii_case("CloseBracket") || name == "]" {
            &[Key::CloseBracket]
        } else if name.eq_ignore_ascii_case("Tab") {
            &[Key::Tab]
        } else if name.eq_ignore_ascii_case("Space") {
            &[Key::Space]
        } else if name.eq_ignore_ascii_case("Enter") {
            &[Key::Enter]
        } else if name.eq_ignore_ascii_case("Backspace") {
            &[Key::Backspace]
        } else if name.eq_ignore_ascii_case("Delete") {
            &[Key::Delete]
        } else if name.eq_ignore_ascii_case("Insert") {
            &[Key::Insert]
        } else if name.eq_ignore_ascii_case("Home") {
            &[Key::Home]
        } else if name.eq_ignore_ascii_case("End") {
            &[Key::End]
        } else if name.eq_ignore_ascii_case("PageUp") {
            &[Key::PageUp]
        } else if name.eq_ignore_ascii_case("PageDown") {
            &[Key::PageDown]
        } else if name.eq_ignore_ascii_case("ArrowUp") {
            &[Key::ArrowUp]
        } else if name.eq_ignore_ascii_case("ArrowDown") {
            &[Key::ArrowDown]
        } else if name.eq_ignore_ascii_case("ArrowLeft") {
            &[Key::ArrowLeft]
        } else if name.eq_ignore_ascii_case("ArrowRight") {
            &[Key::ArrowRight]
        } else {
            &[]
        }
    }

    fn consume_configured_keybinding(
        input: &mut egui::InputState,
        kb: &Keybinding,
        allow_extra_shift: bool,
    ) -> bool {
        let keys = Self::config_name_to_egui_keys(&kb.key);
        let mods = egui::Modifiers {
            ctrl: kb.ctrl,
            shift: kb.shift,
            alt: kb.alt,
            ..Default::default()
        };
        for &k in keys {
            if input.consume_key(mods, k) {
                return true;
            }
            if allow_extra_shift && !kb.shift {
                let shift_mods = egui::Modifiers {
                    ctrl: kb.ctrl,
                    shift: true,
                    alt: kb.alt,
                    ..Default::default()
                };
                if input.consume_key(shift_mods, k) {
                    return true;
                }
            }
        }
        false
    }

    fn handle_keyboard_input(&mut self, ctx: &Context) {
        if self.editing_tab.is_some() {
            return;
        }

        if self.tab_context_menu.is_some() {
            let esc_pressed =
                ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape));
            if esc_pressed {
                self.tab_context_menu = None;
                ctx.request_repaint();
            }
            return;
        }

        if self.pane_context_menu.is_some() {
            let esc_pressed =
                ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape));
            if esc_pressed {
                self.pane_context_menu = None;
                ctx.request_repaint();
            }
            return;
        }

        if self.titlebar_menu.is_some() {
            let esc_pressed =
                ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape));
            if esc_pressed {
                self.titlebar_menu = None;
                ctx.request_repaint();
            }
            return;
        }

        if self.about_open {
            let esc_pressed =
                ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape));
            if esc_pressed {
                self.about_open = false;
                ctx.request_repaint();
            }
            return;
        }

        if self.settings_open {
            if let Some(target_action) = self.listening_shortcut {
                let mut captured: Option<Keybinding> = None;
                let mut cancel_listen = false;

                ctx.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, Key::Escape) {
                        cancel_listen = true;
                        return;
                    }
                    for event in &input.events {
                        if let Event::Key {
                            key,
                            pressed: true,
                            modifiers,
                            ..
                        } = event
                        {
                            if *key == Key::Escape && !modifiers.ctrl && !modifiers.alt && !modifiers.shift {
                                cancel_listen = true;
                                break;
                            }
                            let is_fn_key = matches!(
                                key,
                                Key::F1
                                    | Key::F2
                                    | Key::F3
                                    | Key::F4
                                    | Key::F5
                                    | Key::F6
                                    | Key::F7
                                    | Key::F8
                                    | Key::F9
                                    | Key::F10
                                    | Key::F11
                                    | Key::F12
                            );
                            if (modifiers.ctrl || modifiers.alt || modifiers.shift || is_fn_key)
                                && Self::egui_key_to_config_name(*key).is_some()
                            {
                                if let Some(key_name) = Self::egui_key_to_config_name(*key) {
                                    captured = Some(Keybinding::new(
                                        modifiers.ctrl,
                                        modifiers.shift,
                                        modifiers.alt,
                                        key_name,
                                    ));
                                    break;
                                }
                            }
                        }
                    }
                });

                if cancel_listen {
                    self.listening_shortcut = None;
                    self.shortcut_notice = None;
                    ctx.request_repaint();
                } else if let Some(new_kb) = captured {
                    if let Some(conflict_action) =
                        self.config.keybindings.find_conflict(target_action, &new_kb)
                    {
                        self.shortcut_notice = Some(format!(
                            "Colisión: {} ya está asignado a '{}'",
                            new_kb.display_label(),
                            conflict_action.label()
                        ));
                    } else {
                        if let Err(err) = self.config.set_keybinding(target_action, new_kb) {
                            self.last_error = Some(err.to_string());
                        }
                        self.listening_shortcut = None;
                        self.shortcut_notice = None;
                    }
                    ctx.request_repaint();
                }
                return;
            }

            let open_settings_kb = self.config.keybindings.open_settings.clone();
            let mut close_settings = false;
            ctx.input_mut(|input| {
                if input.consume_key(egui::Modifiers::NONE, Key::Escape)
                    || Self::consume_configured_keybinding(input, &open_settings_kb, false)
                {
                    close_settings = true;
                }
            });
            if close_settings {
                self.settings_open = false;
                self.listening_shortcut = None;
                self.shortcut_notice = None;
                ctx.request_repaint();
            }
            return;
        }

        let kb_cfg = self.config.keybindings.clone();

        let mut open_settings_requested = false;
        let mut open_usage_requested = false;
        let mut toggle_sidebar_requested = false;
        let mut spawn_requested = false;
        let mut split_vert_requested = false;
        let mut split_horiz_requested = false;
        let mut close_pane_requested = false;
        let mut close_tab_requested = false;
        let mut cycle_tab_next = false;
        let mut cycle_tab_prev = false;
        let mut cycle_pane_next = false;
        let mut cycle_pane_prev = false;
        let mut direct_tab_target: Option<usize> = None;
        let mut zoom_in_requested = false;
        let mut zoom_out_requested = false;
        let mut zoom_reset_requested = false;
        let mut copy_selection_requested = false;
        let mut request_clipboard_paste = false;
        let mut pasted_chunks: Vec<String> = Vec::new();
        let mut outgoing_bytes: Vec<u8> = Vec::new();

        let has_active_selection = self
            .tabs
            .get(self.active_tab)
            .and_then(|t| t.focused_pane())
            .and_then(|p| p.selection)
            .is_some();

        ctx.input_mut(|input| {
            if Self::consume_configured_keybinding(input, &kb_cfg.open_settings, false) {
                open_settings_requested = true;
                return;
            }

            if Self::consume_configured_keybinding(input, &kb_cfg.open_usage, false) {
                open_usage_requested = true;
                return;
            }

            if Self::consume_configured_keybinding(input, &kb_cfg.toggle_sidebar, false) {
                toggle_sidebar_requested = true;
                return;
            }

            if Self::consume_configured_keybinding(input, &kb_cfg.zoom_in, true) {
                zoom_in_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.zoom_out, true) {
                zoom_out_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.zoom_reset, false) {
                zoom_reset_requested = true;
            }

            if has_active_selection
                && Self::consume_configured_keybinding(input, &kb_cfg.copy, false)
            {
                copy_selection_requested = true;
            }

            if Self::consume_configured_keybinding(input, &kb_cfg.paste, false) {
                request_clipboard_paste = true;
            }

            if Self::consume_configured_keybinding(input, &kb_cfg.split_vertical, false) {
                split_vert_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.split_horizontal, false) {
                split_horiz_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.close_pane, false) {
                close_pane_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.new_tab, false) {
                spawn_requested = true;
            } else if Self::consume_configured_keybinding(input, &kb_cfg.close_tab, false) {
                close_tab_requested = true;
            }

            // Pane cycling shortcuts (Alt+[ / Alt+] or Ctrl+Shift+Left / Ctrl+Shift+Right)
            if input.consume_key(
                egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::ArrowLeft,
            ) || input.consume_key(egui::Modifiers::ALT, Key::OpenBracket)
            {
                cycle_pane_prev = true;
            } else if input.consume_key(
                egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::ArrowRight,
            ) || input.consume_key(egui::Modifiers::ALT, Key::CloseBracket)
            {
                cycle_pane_next = true;
            }

            // Tab cycling (Ctrl+Tab, Ctrl+Shift+Tab)
            if input.consume_key(
                egui::Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
                Key::Tab,
            ) {
                cycle_tab_prev = true;
            } else if input.consume_key(egui::Modifiers::CTRL, Key::Tab) {
                cycle_tab_next = true;
            }

            let alt_num_keys = [
                (Key::Num1, 0usize),
                (Key::Num2, 1usize),
                (Key::Num3, 2usize),
                (Key::Num4, 3usize),
                (Key::Num5, 4usize),
                (Key::Num6, 5usize),
                (Key::Num7, 6usize),
                (Key::Num8, 7usize),
                (Key::Num9, 8usize),
            ];
            for (num_key, target_idx) in alt_num_keys {
                if input.consume_key(egui::Modifiers::ALT, num_key) {
                    direct_tab_target = Some(target_idx);
                    break;
                }
            }

            if open_settings_requested
                || spawn_requested
                || split_vert_requested
                || split_horiz_requested
                || close_pane_requested
                || close_tab_requested
                || cycle_tab_next
                || cycle_tab_prev
                || cycle_pane_next
                || cycle_pane_prev
                || direct_tab_target.is_some()
                || zoom_in_requested
                || zoom_out_requested
                || zoom_reset_requested
                || copy_selection_requested
                || request_clipboard_paste
            {
                return;
            }

            for event in &input.events {
                match event {
                    Event::Copy => {
                        if has_active_selection {
                            copy_selection_requested = true;
                        } else if input.modifiers.ctrl && !input.modifiers.shift {
                            outgoing_bytes.push(0x03);
                        }
                    }
                    Event::Paste(text) => {
                        if !text.is_empty() {
                            pasted_chunks.push(text.clone());
                        }
                    }
                    Event::Text(text) => {
                        if !input.modifiers.ctrl && !input.modifiers.command && !input.modifiers.alt
                        {
                            outgoing_bytes.extend_from_slice(text.as_bytes());
                        }
                    }
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        if *key == Key::Backspace {
                            if modifiers.ctrl {
                                outgoing_bytes.push(0x17);
                            } else if modifiers.alt {
                                outgoing_bytes.extend_from_slice(b"\x1b\x7f");
                            } else {
                                outgoing_bytes.push(0x7F);
                            }
                            continue;
                        }

                        if modifiers.ctrl {
                            match key {
                                Key::V => {
                                    request_clipboard_paste = true;
                                }
                                Key::ArrowLeft => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;5D");
                                }
                                Key::ArrowRight => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;5C");
                                }
                                Key::ArrowUp => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;5A");
                                }
                                Key::ArrowDown => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;5B");
                                }
                                Key::Delete => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[3;5~");
                                }
                                Key::C => {
                                    if has_active_selection {
                                        copy_selection_requested = true;
                                    } else if !modifiers.shift {
                                        outgoing_bytes.push(0x03);
                                    }
                                }
                                Key::D if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x04);
                                }
                                Key::L if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x0C);
                                }
                                Key::Z if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x1A);
                                }
                                Key::A if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x01);
                                }
                                Key::E if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x05);
                                }
                                Key::U if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x15);
                                }
                                Key::K if !modifiers.shift && !modifiers.alt => {
                                    outgoing_bytes.push(0x0B);
                                }
                                _ => {}
                            }
                        } else if modifiers.alt {
                            match key {
                                Key::ArrowLeft => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;3D");
                                }
                                Key::ArrowRight => {
                                    outgoing_bytes.extend_from_slice(b"\x1b[1;3C");
                                }
                                Key::B => {
                                    outgoing_bytes.extend_from_slice(b"\x1bb");
                                }
                                Key::F => {
                                    outgoing_bytes.extend_from_slice(b"\x1bf");
                                }
                                Key::D => {
                                    outgoing_bytes.extend_from_slice(b"\x1bd");
                                }
                                _ => {}
                            }
                        } else {
                            match key {
                                Key::Enter => outgoing_bytes.push(b'\r'),
                                Key::Tab => outgoing_bytes.push(b'\t'),
                                Key::Escape => outgoing_bytes.push(0x1B),
                                Key::ArrowUp => outgoing_bytes.extend_from_slice(b"\x1b[A"),
                                Key::ArrowDown => outgoing_bytes.extend_from_slice(b"\x1b[B"),
                                Key::ArrowRight => outgoing_bytes.extend_from_slice(b"\x1b[C"),
                                Key::ArrowLeft => outgoing_bytes.extend_from_slice(b"\x1b[D"),
                                Key::Home => outgoing_bytes.extend_from_slice(b"\x1b[H"),
                                Key::End => outgoing_bytes.extend_from_slice(b"\x1b[F"),
                                Key::Delete => outgoing_bytes.extend_from_slice(b"\x1b[3~"),
                                Key::PageUp => outgoing_bytes.extend_from_slice(b"\x1b[5~"),
                                Key::PageDown => outgoing_bytes.extend_from_slice(b"\x1b[6~"),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        if open_settings_requested {
            self.titlebar_menu = None;
            self.about_open = false;
            self.settings_open = true;
            self.listening_shortcut = None;
            self.shortcut_notice = None;
            ctx.request_repaint();
            return;
        }

        if open_usage_requested {
            self.open_or_focus_usage_tab(ctx);
            return;
        }

        if toggle_sidebar_requested {
            self.sidebar_open = !self.sidebar_open;
            ctx.request_repaint();
            return;
        }

        if copy_selection_requested {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                if let Some(pane) = tab.focused_pane_mut() {
                    if let Some((start, end)) = pane.selection.take() {
                        pane.drag_origin = None;
                        let copied = pane.session.extract_text(start, end);
                        ctx.copy_text(copied);
                        ctx.request_repaint();
                    }
                }
            }
            return;
        }

        if zoom_in_requested {
            self.config.increase_font_size();
            ctx.request_repaint();
            return;
        }

        if zoom_out_requested {
            self.config.decrease_font_size();
            ctx.request_repaint();
            return;
        }

        if zoom_reset_requested {
            self.config.reset_font_size();
            ctx.request_repaint();
            return;
        }

        if spawn_requested {
            let (rows, cols) = self.last_canvas_size;
            if let Err(err) = self.spawn_tab(ctx, rows, cols) {
                self.last_error = Some(err.to_string());
            }
            ctx.request_repaint();
            return;
        }

        if split_vert_requested {
            if let Err(err) = self.split_active_pane(ctx, SplitDirection::Vertical) {
                self.last_error = Some(err.to_string());
            }
            ctx.request_repaint();
            return;
        }

        if split_horiz_requested {
            if let Err(err) = self.split_active_pane(ctx, SplitDirection::Horizontal) {
                self.last_error = Some(err.to_string());
            }
            ctx.request_repaint();
            return;
        }

        if close_pane_requested || close_tab_requested {
            if let Some(tab) = self.tabs.get(self.active_tab) {
                let tab_idx = self.active_tab;
                if let Some(pane_id) = tab.focused_pane_id() {
                    self.close_pane_or_tab(ctx, tab_idx, pane_id);
                } else {
                    self.close_tab(ctx, tab_idx);
                }
            }
            ctx.request_repaint();
            return;
        }

        if cycle_pane_next {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                tab.cycle_focused_pane(true);
            }
            ctx.request_repaint();
            return;
        }

        if cycle_pane_prev {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                tab.cycle_focused_pane(false);
            }
            ctx.request_repaint();
            return;
        }

        if cycle_tab_next && !self.tabs.is_empty() {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
            ctx.request_repaint();
            return;
        }

        if cycle_tab_prev && !self.tabs.is_empty() {
            if self.active_tab == 0 {
                self.active_tab = self.tabs.len() - 1;
            } else {
                self.active_tab -= 1;
            }
            ctx.request_repaint();
            return;
        }

        if let Some(target_idx) = direct_tab_target {
            if target_idx < self.tabs.len() {
                self.active_tab = target_idx;
                ctx.request_repaint();
            }
            return;
        }

        if request_clipboard_paste && pasted_chunks.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
        }

        if !pasted_chunks.is_empty() {
            let combined = pasted_chunks.join("");
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                if let Some(pane) = tab.focused_pane_mut() {
                    pane.scroll_offset = 0;
                    self.usage_tracker.record_pasted_text(pane.id, &combined);
                    if let Err(err) = pane.session.paste_text(&combined) {
                        self.last_error = Some(err.to_string());
                    }
                    ctx.request_repaint();
                }
            }
        }

        if !outgoing_bytes.is_empty() {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                if let Some(pane) = tab.focused_pane_mut() {
                    pane.scroll_offset = 0;
                    self.usage_tracker
                        .record_input_bytes(pane.id, &outgoing_bytes);
                    if let Err(err) = pane.session.write_bytes(&outgoing_bytes) {
                        self.last_error = Some(err.to_string());
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, ctx: &Context, panel_rect: Rect, colors: &UiColors) {
        let mut tree_actions: Vec<TreeAction> = Vec::new();
        let mut save_sidebar_width = false;
        let mut save_git_panel_height = false;

        ui.painter().rect_filled(panel_rect, 0.0, colors.sidebar_bg);

        let max_avail_git_height = (panel_rect.height() - 48.0)
            .clamp(MIN_GIT_PANEL_HEIGHT, MAX_GIT_PANEL_HEIGHT);
        let footer_height = AppConfig::clamp_git_panel_height(self.config.git_panel_height)
            .min(max_avail_git_height);

        let footer_rect = Rect::from_min_size(
            Pos2::new(
                panel_rect.min.x,
                (panel_rect.max.y - footer_height).max(panel_rect.min.y),
            ),
            Vec2::new(panel_rect.width(), footer_height),
        );
        let tree_rect = Rect::from_min_max(
            panel_rect.min,
            Pos2::new(panel_rect.max.x - 1.0, footer_rect.min.y - 1.0),
        );

        // 1. Árbol de Archivos (arranca directo arriba con un pequeño padding superior)
        if tree_rect.height() > 10.0 {
            let mut child_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(tree_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child_ui.spacing_mut().item_spacing = Vec2::ZERO;

            egui::ScrollArea::vertical()
                .id_salt("project_tree_scroll")
                .auto_shrink([false, false])
                .show(&mut child_ui, |scroll_ui| {
                    scroll_ui.add_space(6.0);
                    Self::render_tree_nodes(
                        scroll_ui,
                        &self.tree_nodes,
                        &self.expanded_dirs,
                        0,
                        &mut tree_actions,
                        colors,
                    );
                    scroll_ui.add_space(6.0);
                });
        }

        // 3. Sección inferior de Git
        {
            let painter = ui.painter_at(footer_rect);
            painter.rect_filled(footer_rect, 0.0, colors.sidebar_bg);
            painter.line_segment(
                [
                    Pos2::new(footer_rect.min.x, footer_rect.min.y),
                    Pos2::new(footer_rect.max.x, footer_rect.min.y),
                ],
                Stroke::new(1.0_f32, colors.border),
            );

            let top_row_y = footer_rect.min.y + 16.0;

            let branch_color = if !self.git_info.is_repo {
                colors.muted_text
            } else if self.git_info.recent_changes.is_empty() {
                colors.accent
            } else {
                colors.git_branch
            };

            let branch_font = FontId::new(11.0, FontFamily::Monospace);
            let branch_label = Self::truncate_with_ellipsis(
                ui,
                &self.git_info.branch,
                &branch_font,
                (footer_rect.width() - 40.0).max(16.0),
            );
            painter.text(
                Pos2::new(footer_rect.min.x + 12.0, top_row_y),
                egui::Align2::LEFT_CENTER,
                branch_label,
                branch_font,
                branch_color,
            );

            let total_changes = self.git_info.recent_changes.len();
            if total_changes > 0 {
                painter.text(
                    Pos2::new(footer_rect.max.x - 10.0, top_row_y),
                    egui::Align2::RIGHT_CENTER,
                    format!("{total_changes}"),
                    FontId::new(10.5, FontFamily::Monospace),
                    colors.git_modified,
                );
            }

            let git_list_rect = Rect::from_min_max(
                Pos2::new(footer_rect.min.x, footer_rect.min.y + 26.0),
                Pos2::new(footer_rect.max.x - 1.0, footer_rect.max.y),
            );
            if git_list_rect.height() > 12.0 && !self.git_info.recent_changes.is_empty() {
                let mut git_child_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(git_list_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                git_child_ui.spacing_mut().item_spacing = Vec2::ZERO;

                let change_font = FontId::new(10.5, FontFamily::Monospace);
                let row_w = (git_list_rect.width() - 12.0).max(20.0);

                egui::ScrollArea::vertical()
                    .id_salt("git_changes_scroll")
                    .auto_shrink([false, false])
                    .show(&mut git_child_ui, |scroll_ui| {
                        for change in &self.git_info.recent_changes {
                            let (row_outer_rect, _) = scroll_ui.allocate_exact_size(
                                Vec2::new(git_list_rect.width(), 18.0),
                                Sense::hover(),
                            );
                            let item_rect = Rect::from_min_size(
                                Pos2::new(row_outer_rect.min.x + 6.0, row_outer_rect.min.y),
                                Vec2::new(row_w, 17.0),
                            );
                            let item_id = scroll_ui
                                .make_persistent_id(("git_change_item", &change.rel_path));
                            let item_resp =
                                scroll_ui.interact(item_rect, item_id, Sense::click());

                            if scroll_ui.is_rect_visible(item_rect) {
                                let row_painter = scroll_ui.painter_at(item_rect);
                                if item_resp.hovered() {
                                    row_painter.rect_filled(
                                        item_rect,
                                        2.0,
                                        colors.row_hover_bg,
                                    );
                                }

                                let (badge_ch, badge_color) = match change.status {
                                    GitStatus::Untracked | GitStatus::Added => {
                                        ('+', colors.accent)
                                    }
                                    GitStatus::Deleted => {
                                        ('-', Color32::from_rgb(0xEF, 0x44, 0x44))
                                    }
                                    _ => ('●', colors.git_modified),
                                };

                                let item_cy = item_rect.center().y;
                                row_painter.text(
                                    Pos2::new(footer_rect.min.x + 14.0, item_cy),
                                    egui::Align2::LEFT_CENTER,
                                    badge_ch.to_string(),
                                    change_font.clone(),
                                    badge_color,
                                );

                                let display_name = Self::truncate_with_ellipsis(
                                    scroll_ui,
                                    &change.rel_path,
                                    &change_font,
                                    (footer_rect.width() - 36.0).max(16.0),
                                );
                                row_painter.text(
                                    Pos2::new(footer_rect.min.x + 28.0, item_cy),
                                    egui::Align2::LEFT_CENTER,
                                    display_name,
                                    change_font.clone(),
                                    colors.file_text,
                                );
                            }

                            if item_resp.clicked() {
                                tree_actions
                                    .push(TreeAction::SelectFile(change.rel_path.clone()));
                            }
                        }
                        scroll_ui.add_space(4.0);
                    });
            }
        }

        // 4. Handle de redimensionamiento horizontal superior del panel de Git (cursor ResizeVertical)
        {
            let git_hit_rect = Rect::from_min_max(
                Pos2::new(footer_rect.min.x, footer_rect.min.y - 3.0),
                Pos2::new(footer_rect.max.x - 3.0, footer_rect.min.y + 3.0),
            );
            let git_resize_id = ui.make_persistent_id("git_panel_top_resize_handle");
            let git_resize_resp = ui.interact(git_hit_rect, git_resize_id, Sense::drag());

            if git_resize_resp.hovered() || git_resize_resp.dragged() {
                ctx.set_cursor_icon(CursorIcon::ResizeVertical);
            }
            if git_resize_resp.dragged() {
                if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                    let desired_h = (panel_rect.max.y - pos.y)
                        .clamp(MIN_GIT_PANEL_HEIGHT, max_avail_git_height);
                    self.config.git_panel_height =
                        AppConfig::clamp_git_panel_height(desired_h);
                    ctx.request_repaint();
                }
            }
            if git_resize_resp.drag_stopped() {
                save_git_panel_height = true;
            }
        }

        // 5. Borde derecho del sidebar (1px solid) y handle de arrastre (área de hit de 6px, cursor ResizeHorizontal)
        ui.painter().line_segment(
            [
                Pos2::new(panel_rect.max.x - 0.5, panel_rect.min.y),
                Pos2::new(panel_rect.max.x - 0.5, panel_rect.max.y),
            ],
            Stroke::new(1.0_f32, colors.border),
        );

        let sidebar_hit_rect = Rect::from_min_max(
            Pos2::new(panel_rect.max.x - 3.0, panel_rect.min.y),
            Pos2::new(panel_rect.max.x + 3.0, panel_rect.max.y),
        );
        let sidebar_resize_id = ui.make_persistent_id("sidebar_right_resize_handle");
        let sidebar_resize_resp =
            ui.interact(sidebar_hit_rect, sidebar_resize_id, Sense::drag());

        if sidebar_resize_resp.hovered() || sidebar_resize_resp.dragged() {
            ctx.set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if sidebar_resize_resp.dragged() {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                let desired_w = pos.x - panel_rect.min.x;
                self.config.sidebar_width = AppConfig::clamp_sidebar_width(desired_w);
                ctx.request_repaint();
            }
        }
        if sidebar_resize_resp.drag_stopped() {
            save_sidebar_width = true;
        }

        if save_sidebar_width {
            if let Err(err) = self.config.set_sidebar_width(self.config.sidebar_width) {
                self.last_error = Some(err.to_string());
            }
        }
        if save_git_panel_height {
            if let Err(err) = self
                .config
                .set_git_panel_height(self.config.git_panel_height)
            {
                self.last_error = Some(err.to_string());
            }
        }

        for action in tree_actions {
            match action {
                TreeAction::ToggleDir(path) => {
                    if !self.expanded_dirs.remove(&path) {
                        self.expanded_dirs.insert(path);
                    }
                }
                TreeAction::SelectFile(rel_path) => {
                    self.send_path_to_active_terminal(ctx, &rel_path);
                }
            }
        }
    }

    fn render_tree_nodes(
        ui: &mut egui::Ui,
        nodes: &[FileNode],
        expanded_dirs: &HashSet<PathBuf>,
        depth: usize,
        actions: &mut Vec<TreeAction>,
        colors: &UiColors,
    ) {
        let avail_width = ui.available_width().max(120.0);
        let font_id = FontId::new(12.0, FontFamily::Monospace);
        let prefix_font_id = FontId::new(11.0, FontFamily::Monospace);

        for node in nodes {
            let (row_rect, resp) =
                ui.allocate_exact_size(Vec2::new(avail_width, TREE_ROW_HEIGHT), Sense::click());

            if ui.is_rect_visible(row_rect) {
                let painter = ui.painter_at(row_rect);

                if resp.hovered() {
                    painter.rect_filled(row_rect, 0.0, colors.row_hover_bg);
                }

                let indent_x = row_rect.min.x + 10.0 + (depth as f32) * TREE_INDENT_PX;
                let center_y = row_rect.center().y;

                let is_expanded = node.is_dir && expanded_dirs.contains(&node.path);

                let text_color = if node.is_ignored {
                    colors.ignored_text
                } else if node.is_dir {
                    colors.header_text
                } else {
                    colors.file_text
                };

                let has_git_dot = !node.is_ignored
                    && matches!(
                        node.git_status,
                        GitStatus::Modified
                            | GitStatus::Deleted
                            | GitStatus::Untracked
                            | GitStatus::Added
                    );
                let right_reserved = if has_git_dot { 22.0 } else { 8.0 };
                let avail_name_width =
                    (row_rect.max.x - right_reserved - (indent_x + 13.0)).max(12.0);
                let display_name =
                    Self::truncate_with_ellipsis(ui, &node.name, &font_id, avail_name_width);

                if node.is_dir {
                    let arrow = if is_expanded { "▾" } else { "▸" };
                    painter.text(
                        Pos2::new(indent_x, center_y),
                        egui::Align2::LEFT_CENTER,
                        arrow,
                        prefix_font_id.clone(),
                        if node.is_ignored {
                            colors.ignored_text
                        } else {
                            colors.muted_text
                        },
                    );
                    painter.text(
                        Pos2::new(indent_x + 13.0, center_y),
                        egui::Align2::LEFT_CENTER,
                        display_name,
                        font_id.clone(),
                        text_color,
                    );
                } else {
                    let prefix = Self::file_prefix(&node.name);
                    painter.text(
                        Pos2::new(indent_x, center_y),
                        egui::Align2::LEFT_CENTER,
                        prefix,
                        prefix_font_id.clone(),
                        if node.is_ignored {
                            colors.ignored_text
                        } else {
                            colors.muted_text
                        },
                    );
                    painter.text(
                        Pos2::new(indent_x + 13.0, center_y),
                        egui::Align2::LEFT_CENTER,
                        display_name,
                        font_id.clone(),
                        text_color,
                    );
                }

                if !node.is_ignored {
                    match node.git_status {
                        GitStatus::Modified | GitStatus::Deleted => {
                            painter.circle_filled(
                                Pos2::new(row_rect.max.x - 12.0, center_y),
                                2.8,
                                colors.git_modified,
                            );
                        }
                        GitStatus::Untracked | GitStatus::Added => {
                            painter.circle_filled(
                                Pos2::new(row_rect.max.x - 12.0, center_y),
                                2.8,
                                colors.accent,
                            );
                        }
                        _ => {}
                    }
                }
            }

            if resp.clicked() {
                if node.is_dir {
                    actions.push(TreeAction::ToggleDir(node.path.clone()));
                } else {
                    actions.push(TreeAction::SelectFile(node.rel_path.clone()));
                }
            }

            if node.is_dir && expanded_dirs.contains(&node.path) && !node.children.is_empty() {
                Self::render_tree_nodes(
                    ui,
                    &node.children,
                    expanded_dirs,
                    depth + 1,
                    actions,
                    colors,
                );
            }
        }
    }

    fn file_prefix(name: &str) -> &'static str {
        if name.starts_with('.') {
            "·"
        } else if name.ends_with(".rs")
            || name.ends_with(".toml")
            || name.ends_with(".ts")
            || name.ends_with(".tsx")
            || name.ends_with(".js")
            || name.ends_with(".py")
            || name.ends_with(".json")
        {
            "◇"
        } else if name.ends_with(".md") || name.ends_with(".txt") {
            "≡"
        } else {
            "·"
        }
    }

    fn truncate_with_ellipsis<'a>(
        ui: &egui::Ui,
        text: &'a str,
        font_id: &FontId,
        max_width: f32,
    ) -> Cow<'a, str> {
        if max_width <= 0.0 || text.is_empty() {
            return Cow::Borrowed("");
        }
        let char_w = ui
            .fonts(|f| f.glyph_width(font_id, 'M').max(f.glyph_width(font_id, ' ')))
            .max(1.0);
        let max_chars = (max_width / char_w).floor() as usize;
        let char_count = text.chars().count();
        if char_count <= max_chars {
            return Cow::Borrowed(text);
        }
        if max_chars <= 3 {
            return Cow::Owned(".".repeat(max_chars));
        }
        let keep = max_chars - 3;
        let prefix: String = text.chars().take(keep).collect();
        Cow::Owned(format!("{prefix}..."))
    }

    fn render_title_bar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        rect: Rect,
        sidebar_width: f32,
        colors: &UiColors,
    ) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, colors.sidebar_bg);
        let h = rect.height();

        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        let toggle_btn_w = 34.0;
        let toggle_rect = Rect::from_min_size(rect.min, Vec2::new(toggle_btn_w, h));
        let toggle_resp = ui.interact(
            toggle_rect,
            ui.make_persistent_id("titlebar_sidebar_toggle_btn"),
            Sense::click(),
        );
        if toggle_resp.hovered() {
            let hover_rect = toggle_rect.shrink2(Vec2::new(4.0, 5.0));
            painter.rect_filled(hover_rect, 3.0, colors.row_hover_bg);
            painter.rect_stroke(
                hover_rect,
                3.0,
                Stroke::new(1.0_f32, colors.border),
                egui::StrokeKind::Inside,
            );
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        }

        let icon_color = if toggle_resp.hovered() {
            colors.header_text
        } else {
            colors.muted_text
        };
        let icon_rect = Rect::from_center_size(toggle_rect.center(), Vec2::new(14.0, 11.0));
        let divider_x = icon_rect.min.x + 4.5;
        if self.sidebar_open {
            let sidebar_slice = Rect::from_min_max(
                Pos2::new(icon_rect.min.x + 0.5, icon_rect.min.y + 0.5),
                Pos2::new(divider_x, icon_rect.max.y - 0.5),
            );
            painter.rect_filled(sidebar_slice, 1.0, icon_color.gamma_multiply(0.35));
        }
        painter.rect_stroke(
            icon_rect,
            1.5,
            Stroke::new(1.0_f32, icon_color),
            egui::StrokeKind::Inside,
        );
        painter.line_segment(
            [
                Pos2::new(divider_x, icon_rect.min.y + 0.5),
                Pos2::new(divider_x, icon_rect.max.y - 0.5),
            ],
            Stroke::new(1.0_f32, icon_color),
        );

        let tabs_start_x = if self.sidebar_open {
            rect.min.x + sidebar_width + 1.0
        } else {
            toggle_rect.max.x + 4.0
        };

        if self.sidebar_open && tabs_start_x > toggle_rect.max.x {
            let left_drag_rect = Rect::from_min_max(
                Pos2::new(toggle_rect.max.x, rect.min.y),
                Pos2::new(tabs_start_x, rect.max.y),
            );
            let left_drag_id = ui.make_persistent_id("titlebar_left_drag_zone");
            let left_drag_resp = ui.interact(left_drag_rect, left_drag_id, Sense::click_and_drag());
            if left_drag_resp.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if left_drag_resp.double_clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
        }

        // Cálculo de zonas derechas (Controles de ventana + Botón discreto de Settings)
        let win_btn_w = 38.0;
        let win_controls_w = win_btn_w * 3.0;
        let win_controls_start_x = rect.max.x - win_controls_w;

        let settings_btn_w = 36.0;
        let settings_start_x = win_controls_start_x - settings_btn_w - 4.0;

        let mut x_cursor = tabs_start_x;
        let plus_btn_w = 30.0;
        let min_drag_gap = 28.0;
        let avail_tabs_width =
            (settings_start_x - x_cursor - plus_btn_w - min_drag_gap).max(72.0);
        let editing_idx = self.editing_tab.as_ref().map(|(idx, _, _)| *idx);
        let pinned_total = self.pinned_tab_count();
        let mut compact_pinned_count = 0usize;
        let mut regular_count = 0usize;
        for (idx, tab) in self.tabs.iter().enumerate() {
            if tab.pinned && editing_idx != Some(idx) {
                compact_pinned_count += 1;
            } else {
                regular_count += 1;
            }
        }
        let desired_pinned_w = 78.0_f32;
        let max_pinned_total = if regular_count > 0 {
            (avail_tabs_width - (regular_count as f32) * 72.0)
                .max((compact_pinned_count as f32) * 48.0)
        } else {
            avail_tabs_width
        };
        let pinned_tab_width = if compact_pinned_count > 0 {
            (max_pinned_total / compact_pinned_count as f32).clamp(48.0, desired_pinned_w)
        } else {
            desired_pinned_w
        };
        let used_by_pinned = pinned_tab_width * (compact_pinned_count as f32);
        let regular_tab_width = if regular_count > 0 {
            ((avail_tabs_width - used_by_pinned).max(72.0) / regular_count as f32)
                .clamp(72.0, 165.0)
        } else {
            165.0
        };
        let font_id = FontId::new(12.0, FontFamily::Monospace);

        let mut tab_to_activate: Option<usize> = None;
        let mut tab_to_close: Option<usize> = None;
        let mut tab_to_open_menu: Option<(usize, Pos2)> = None;
        let mut tab_to_start_edit: Option<(usize, String)> = None;
        let mut commit_edit: Option<(usize, String)> = None;
        let mut cancel_edit = false;
        let mut toggle_titlebar_menu = false;
        let toggle_sidebar = toggle_resp.clicked();
        let mut active_tab_span: Option<(f32, f32)> = None;

        let tab_top_pad = 5.0;
        let tab_top_rounding = egui::CornerRadius {
            nw: 6,
            ne: 6,
            sw: 0,
            se: 0,
        };

        let now = Instant::now();
        let total_tabs = self.tabs.len();
        for (idx, tab) in self.tabs.iter_mut().enumerate() {
            let tracker = &mut self.usage_tracker;
            tab.for_each_pane_mut(&mut |pane| {
                let dirty = pane.session.take_dirty();
                tracker.sample_pane_grid(pane.id, pane.session.grid(), dirty, now);
                pane.detected_agent = pane.session.active_agent();
                if now.duration_since(pane.last_alive_check) >= ALIVE_POLL_INTERVAL {
                    pane.last_alive_check = now;
                    if let Ok(alive) = pane.session.is_alive() {
                        pane.last_alive = alive;
                    }
                }
            });

            let is_active = idx == self.active_tab;
            let is_editing_this = editing_idx == Some(idx);
            let show_close_btn = !tab.pinned;
            let this_tab_width = if tab.pinned && !is_editing_this {
                pinned_tab_width
            } else {
                regular_tab_width
            };
            let tab_min_x = x_cursor.max(tabs_start_x);
            let tab_rect = Rect::from_min_max(
                Pos2::new(tab_min_x, rect.min.y + tab_top_pad),
                Pos2::new(tab_min_x + this_tab_width, rect.max.y),
            );
            if is_active {
                active_tab_span = Some((tab_rect.min.x, tab_rect.max.x));
            }

            let close_width = 24.0;
            let tab_body_rect = if show_close_btn {
                Rect::from_min_size(
                    tab_rect.min,
                    Vec2::new(this_tab_width - close_width, tab_rect.height()),
                )
            } else {
                tab_rect
            };
            let close_btn_rect = Rect::from_min_size(
                Pos2::new(tab_rect.max.x - close_width, tab_rect.min.y),
                Vec2::new(close_width, tab_rect.height()),
            );

            let tab_id = ui.make_persistent_id(("tab_select", tab.num));
            let tab_resp = ui.interact(tab_body_rect, tab_id, Sense::click());

            let close_resp = if show_close_btn {
                let close_id = ui.make_persistent_id(("tab_close", tab.num));
                Some(ui.interact(close_btn_rect, close_id, Sense::click()))
            } else {
                None
            };
            let close_hovered = close_resp.as_ref().map(|r| r.hovered()).unwrap_or(false);
            let close_clicked = close_resp.as_ref().map(|r| r.clicked()).unwrap_or(false);
            let close_secondary_clicked = close_resp
                .as_ref()
                .map(|r| r.secondary_clicked())
                .unwrap_or(false);

            if tab_resp.secondary_clicked() || close_secondary_clicked {
                let pos = ctx
                    .input(|i| i.pointer.interact_pos())
                    .unwrap_or_else(|| Pos2::new(tab_rect.min.x, tab_rect.max.y));
                tab_to_open_menu = Some((idx, pos));
            } else if close_clicked {
                tab_to_close = Some(idx);
            } else if !is_editing_this && tab_resp.double_clicked() {
                tab_to_activate = Some(idx);
                let current_name = tab
                    .custom_title
                    .clone()
                    .unwrap_or_else(|| tab.display_title());
                tab_to_start_edit = Some((idx, current_name));
            } else if tab_resp.clicked() {
                tab_to_activate = Some(idx);
            }

            if close_hovered {
                ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
            }

            let tab_painter = ui.painter_at(tab_rect);
            if is_active {
                tab_painter.rect_filled(tab_rect, tab_top_rounding, colors.terminal_bg);
            } else if tab_resp.hovered() || close_hovered {
                tab_painter.rect_filled(tab_rect, tab_top_rounding, colors.row_hover_bg);
            }

            let has_active_agent = tab.has_active_agent();
            let dot_color = if tab.is_usage() {
                if is_active {
                    colors.accent
                } else {
                    colors.muted_text
                }
            } else if !tab.any_alive() {
                colors.ignored_text
            } else if let Some(custom) = tab.dot_color {
                custom.color32()
            } else if has_active_agent {
                colors.accent
            } else {
                colors.muted_text
            };

            let dot_x = if tab.pinned {
                tab_rect.min.x + 11.0
            } else {
                tab_rect.min.x + 12.0
            };
            tab_painter.circle_filled(
                Pos2::new(dot_x, tab_rect.center().y),
                3.5,
                dot_color,
            );

            let content_right = if show_close_btn {
                close_btn_rect.min.x - 4.0
            } else {
                tab_rect.max.x - 6.0
            };

            if is_editing_this {
                if let Some((_, ref mut edit_buf, ref mut just_opened)) = self.editing_tab {
                    let edit_rect = Rect::from_min_max(
                        Pos2::new(tab_rect.min.x + 20.0, tab_rect.min.y + 6.0),
                        Pos2::new(content_right.max(tab_rect.min.x + 36.0), tab_rect.max.y - 6.0),
                    );
                    let mut edit_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(edit_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    let te_resp = edit_ui.add(
                        egui::TextEdit::singleline(edit_buf)
                            .font(font_id.clone())
                            .frame(true)
                            .desired_width(edit_rect.width()),
                    );
                    let opened_now = *just_opened;
                    if opened_now {
                        te_resp.request_focus();
                        if let Some(mut state) = egui::TextEdit::load_state(ctx, te_resp.id) {
                            let char_count = edit_buf.chars().count();
                            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(char_count),
                            )));
                            egui::TextEdit::store_state(ctx, te_resp.id, state);
                        }
                        *just_opened = false;
                    }
                    let enter_pressed = ctx.input(|i| i.key_pressed(Key::Enter));
                    let esc_pressed = ctx.input(|i| i.key_pressed(Key::Escape));
                    if esc_pressed {
                        cancel_edit = true;
                    } else if !opened_now && (enter_pressed || te_resp.lost_focus()) {
                        commit_edit = Some((idx, edit_buf.clone()));
                    }
                }
            } else {
                let text_color = if has_active_agent {
                    colors.accent
                } else if is_active {
                    colors.header_text
                } else {
                    colors.muted_text
                };

                let text_x = if tab.pinned {
                    tab_rect.min.x + 20.0
                } else {
                    tab_rect.min.x + 22.0
                };
                let raw_label = tab.display_title();
                let max_label_w = (content_right - text_x).max(12.0);
                let label = Self::truncate_with_ellipsis(ui, &raw_label, &font_id, max_label_w);
                tab_painter.text(
                    Pos2::new(text_x, tab_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    label,
                    font_id.clone(),
                    text_color,
                );
            }

            if show_close_btn {
                if close_hovered {
                    let badge_rect =
                        Rect::from_center_size(close_btn_rect.center(), Vec2::new(18.0, 18.0));
                    tab_painter.rect_filled(badge_rect, 2.0, colors.row_hover_bg);
                }

                let close_color = if close_hovered {
                    colors.header_text
                } else {
                    colors.muted_text
                };
                tab_painter.text(
                    close_btn_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "×",
                    FontId::new(13.0, FontFamily::Monospace),
                    close_color,
                );
            } else if pinned_total > 0 && idx + 1 == pinned_total && pinned_total < total_tabs {
                painter.line_segment(
                    [
                        Pos2::new(tab_rect.max.x - 0.5, tab_rect.min.y + 7.0),
                        Pos2::new(tab_rect.max.x - 0.5, tab_rect.max.y - 7.0),
                    ],
                    Stroke::new(1.0_f32, colors.border),
                );
            }

            x_cursor = tab_rect.max.x;
        }

        self.usage_tracker.tick(now);

        if cancel_edit {
            self.editing_tab = None;
        } else if let Some((edit_idx, new_name)) = commit_edit {
            if let Some(tab) = self.tabs.get_mut(edit_idx) {
                let trimmed = new_name.trim();
                if trimmed.is_empty() {
                    tab.custom_title = None;
                } else {
                    tab.custom_title = Some(trimmed.to_string());
                }
            }
            self.editing_tab = None;
        } else if let Some((start_idx, initial_text)) = tab_to_start_edit {
            self.editing_tab = Some((start_idx, initial_text, true));
        }

        // Botón '+' para nueva pestaña
        let plus_rect = Rect::from_min_max(
            Pos2::new(x_cursor + 2.0, rect.min.y + tab_top_pad),
            Pos2::new(x_cursor + 2.0 + plus_btn_w, rect.max.y),
        );
        let plus_id = ui.make_persistent_id("tab_new_plus_btn");
        let plus_resp = ui.interact(plus_rect, plus_id, Sense::click());
        let plus_painter = ui.painter_at(plus_rect);

        if plus_resp.hovered() {
            plus_painter.rect_filled(plus_rect, tab_top_rounding, colors.row_hover_bg);
        }
        plus_painter.text(
            plus_rect.center(),
            egui::Align2::CENTER_CENTER,
            "+",
            FontId::new(15.0, FontFamily::Monospace),
            if plus_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        x_cursor = plus_rect.max.x;

        // 3. Zona de arrastre (StartDrag y doble clic para maximizar/restaurar) en todo el espacio libre
        let drag_end_x = settings_start_x.max(x_cursor);
        if drag_end_x > x_cursor {
            let drag_rect = Rect::from_min_max(
                Pos2::new(x_cursor, rect.min.y),
                Pos2::new(drag_end_x, rect.max.y),
            );
            let drag_id = ui.make_persistent_id("titlebar_empty_drag_zone");
            let drag_resp = ui.interact(drag_rect, drag_id, Sense::click_and_drag());
            if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if drag_resp.double_clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
            }
        }

        let settings_rect = Rect::from_min_size(
            Pos2::new(settings_start_x, rect.min.y),
            Vec2::new(settings_btn_w, h),
        );
        let settings_resp = ui.interact(
            settings_rect,
            ui.make_persistent_id("titlebar_settings_btn"),
            Sense::click(),
        );
        let menu_or_settings_active = self.titlebar_menu.is_some() || self.settings_open;
        if settings_resp.hovered() || menu_or_settings_active {
            painter.rect_filled(settings_rect, 0.0, colors.row_hover_bg);
        }
        if settings_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        }
        painter.text(
            settings_rect.center(),
            egui::Align2::CENTER_CENTER,
            "⚙",
            FontId::new(13.5, FontFamily::Monospace),
            if menu_or_settings_active {
                colors.accent
            } else if settings_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        if settings_resp.clicked() && !self.settings_open && !self.about_open {
            toggle_titlebar_menu = true;
        }

        // 5. Botones custom minimalistas de ventana (— minimizar, □ maximizar/restaurar, × cerrar)
        let min_rect = Rect::from_min_size(
            Pos2::new(win_controls_start_x, rect.min.y),
            Vec2::new(win_btn_w, h),
        );
        let max_rect = Rect::from_min_size(
            Pos2::new(win_controls_start_x + win_btn_w, rect.min.y),
            Vec2::new(win_btn_w, h),
        );
        let close_win_rect = Rect::from_min_size(
            Pos2::new(win_controls_start_x + win_btn_w * 2.0, rect.min.y),
            Vec2::new(win_btn_w, h),
        );

        let min_resp = ui.interact(
            min_rect,
            ui.make_persistent_id("win_btn_minimize"),
            Sense::click(),
        );
        let max_resp = ui.interact(
            max_rect,
            ui.make_persistent_id("win_btn_maximize"),
            Sense::click(),
        );
        let close_win_resp = ui.interact(
            close_win_rect,
            ui.make_persistent_id("win_btn_close"),
            Sense::click(),
        );

        // Botón Minimizar (—)
        if min_resp.hovered() {
            painter.rect_filled(min_rect, 0.0, colors.row_hover_bg);
        }
        let min_stroke = Stroke::new(
            1.2_f32,
            if min_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        let min_c = min_rect.center();
        painter.line_segment(
            [Pos2::new(min_c.x - 5.0, min_c.y), Pos2::new(min_c.x + 5.0, min_c.y)],
            min_stroke,
        );
        if min_resp.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }

        // Botón Maximizar / Restaurar (□)
        if max_resp.hovered() {
            painter.rect_filled(max_rect, 0.0, colors.row_hover_bg);
        }
        let max_stroke = Stroke::new(
            1.2_f32,
            if max_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        let max_c = max_rect.center();
        if is_maximized {
            let back_box =
                Rect::from_center_size(Pos2::new(max_c.x + 1.5, max_c.y - 1.5), Vec2::new(7.5, 7.5));
            let front_box =
                Rect::from_center_size(Pos2::new(max_c.x - 1.5, max_c.y + 1.5), Vec2::new(7.5, 7.5));
            painter.rect_stroke(back_box, 0.0, max_stroke, egui::StrokeKind::Inside);
            painter.rect_filled(
                front_box,
                0.0,
                if max_resp.hovered() {
                    colors.row_hover_bg
                } else {
                    colors.sidebar_bg
                },
            );
            painter.rect_stroke(front_box, 0.0, max_stroke, egui::StrokeKind::Inside);
        } else {
            let box_rect = Rect::from_center_size(max_c, Vec2::new(9.5, 9.5));
            painter.rect_stroke(box_rect, 0.0, max_stroke, egui::StrokeKind::Inside);
        }
        if max_resp.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_maximized));
        }

        // Botón Cerrar (×) con hover rojo suave
        if close_win_resp.hovered() {
            painter.rect_filled(
                close_win_rect,
                0.0,
                Color32::from_rgb(0xC4, 0x2B, 0x1C),
            );
        }
        let close_win_stroke = Stroke::new(
            1.3_f32,
            if close_win_resp.hovered() {
                Color32::WHITE
            } else {
                colors.muted_text
            },
        );
        let close_c = close_win_rect.center();
        painter.line_segment(
            [
                Pos2::new(close_c.x - 4.5, close_c.y - 4.5),
                Pos2::new(close_c.x + 4.5, close_c.y + 4.5),
            ],
            close_win_stroke,
        );
        painter.line_segment(
            [
                Pos2::new(close_c.x + 4.5, close_c.y - 4.5),
                Pos2::new(close_c.x - 4.5, close_c.y + 4.5),
            ],
            close_win_stroke,
        );
        if close_win_resp.clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Borde inferior fino de la titlebar (interrumpido debajo de la pestaña activa para que se funda con el canvas)
        let bottom_painter = ui.painter_at(rect);
        let bottom_y = rect.max.y - 0.5;
        let border_stroke = Stroke::new(1.0_f32, colors.border);
        if let Some((act_min_x, act_max_x)) = active_tab_span {
            if act_min_x > rect.min.x {
                bottom_painter.line_segment(
                    [Pos2::new(rect.min.x, bottom_y), Pos2::new(act_min_x, bottom_y)],
                    border_stroke,
                );
            }
            if act_max_x < rect.max.x {
                bottom_painter.line_segment(
                    [Pos2::new(act_max_x, bottom_y), Pos2::new(rect.max.x, bottom_y)],
                    border_stroke,
                );
            }
        } else {
            bottom_painter.line_segment(
                [Pos2::new(rect.min.x, bottom_y), Pos2::new(rect.max.x, bottom_y)],
                border_stroke,
            );
        }

        if toggle_sidebar {
            self.sidebar_open = !self.sidebar_open;
            ctx.request_repaint();
        }
        if toggle_titlebar_menu {
            if self.titlebar_menu.is_some() {
                self.titlebar_menu = None;
            } else {
                self.editing_tab = None;
                self.tab_context_menu = None;
                self.pane_context_menu = None;
                self.titlebar_menu = Some(TitlebarMenu {
                    anchor_rect: settings_rect,
                    just_opened: true,
                });
            }
            ctx.request_repaint();
        }
        if plus_resp.clicked() {
            let (rows, cols) = self.last_canvas_size;
            if let Err(err) = self.spawn_tab(ctx, rows, cols) {
                self.last_error = Some(err.to_string());
            }
        }

        if let Some((idx, pos)) = tab_to_open_menu {
            self.editing_tab = None;
            self.titlebar_menu = None;
            self.pane_context_menu = None;
            self.tab_context_menu = Some(TabContextMenu {
                tab_idx: idx,
                pos,
                just_opened: true,
            });
            ctx.request_repaint();
        } else if let Some(idx) = tab_to_close {
            self.close_tab(ctx, idx);
        } else if let Some(idx) = tab_to_activate {
            self.active_tab = idx;
            ctx.request_repaint();
        }
    }

    fn render_tab_context_menu(&mut self, ctx: &Context, bounds: Rect, colors: &UiColors) {
        let Some(menu_state) = self.tab_context_menu.as_mut() else {
            return;
        };
        let tab_idx = menu_state.tab_idx;
        let raw_pos = menu_state.pos;
        let just_opened = menu_state.just_opened;
        menu_state.just_opened = false;

        let Some(tab) = self.tabs.get(tab_idx) else {
            self.tab_context_menu = None;
            return;
        };

        let is_usage = tab.is_usage();
        let is_pinned = tab.pinned;
        let current_dot_color = tab.dot_color;
        let is_active_tab = tab_idx == self.active_tab;
        let tab_pane_count = tab.pane_count();
        let active_is_terminal = self
            .tabs
            .get(self.active_tab)
            .map(|t| !t.is_usage())
            .unwrap_or(false);
        let tab_count = self.tabs.len();
        let pinned_count = self.pinned_tab_count();
        let can_move_left = if is_pinned {
            tab_idx > 0
        } else {
            tab_idx > pinned_count
        };
        let can_move_right = if is_pinned {
            tab_idx + 1 < pinned_count
        } else {
            tab_idx + 1 < tab_count
        };
        let can_close_others = self
            .tabs
            .iter()
            .enumerate()
            .any(|(i, t)| i != tab_idx && !t.pinned);
        let can_close_right = self
            .tabs
            .iter()
            .enumerate()
            .any(|(i, t)| i > tab_idx && !t.pinned);

        let split_v_kb = self
            .config
            .keybindings
            .get(ShortcutAction::SplitVertical)
            .display_label();
        let split_h_kb = self
            .config
            .keybindings
            .get(ShortcutAction::SplitHorizontal)
            .display_label();
        let close_kb = self
            .config
            .keybindings
            .get(ShortcutAction::CloseTab)
            .display_label();

        struct MenuRow<'a> {
            label: &'a str,
            shortcut: Option<&'a str>,
            enabled: bool,
            action: TabContextAction,
        }

        let mut sections: Vec<Vec<MenuRow<'_>>> = Vec::new();
        if !is_usage {
            if is_active_tab {
                sections.push(vec![
                    MenuRow {
                        label: "Split Right",
                        shortcut: Some(&split_v_kb),
                        enabled: true,
                        action: TabContextAction::SplitRight,
                    },
                    MenuRow {
                        label: "Split Down",
                        shortcut: Some(&split_h_kb),
                        enabled: true,
                        action: TabContextAction::SplitDown,
                    },
                ]);
            } else if tab_pane_count == 1 {
                sections.push(vec![
                    MenuRow {
                        label: "Move to Split Right",
                        shortcut: None,
                        enabled: active_is_terminal,
                        action: TabContextAction::MoveToSplitRight,
                    },
                    MenuRow {
                        label: "Move to Split Down",
                        shortcut: None,
                        enabled: active_is_terminal,
                        action: TabContextAction::MoveToSplitDown,
                    },
                ]);
            }
        }

        let mut manage_rows = Vec::new();
        manage_rows.push(MenuRow {
            label: "Rename Tab...",
            shortcut: None,
            enabled: true,
            action: TabContextAction::Rename,
        });
        if !is_usage {
            manage_rows.push(MenuRow {
                label: "Duplicate Tab",
                shortcut: None,
                enabled: true,
                action: TabContextAction::Duplicate,
            });
        }
        manage_rows.push(MenuRow {
            label: if is_pinned { "Unpin Tab" } else { "Pin Tab" },
            shortcut: None,
            enabled: true,
            action: TabContextAction::TogglePin,
        });
        manage_rows.push(MenuRow {
            label: "Move Left",
            shortcut: None,
            enabled: can_move_left,
            action: TabContextAction::MoveLeft,
        });
        manage_rows.push(MenuRow {
            label: "Move Right",
            shortcut: None,
            enabled: can_move_right,
            action: TabContextAction::MoveRight,
        });
        sections.push(manage_rows);

        sections.push(vec![
            MenuRow {
                label: "Close Tab",
                shortcut: Some(&close_kb),
                enabled: true,
                action: TabContextAction::Close,
            },
            MenuRow {
                label: "Close Other Tabs",
                shortcut: None,
                enabled: can_close_others,
                action: TabContextAction::CloseOthers,
            },
            MenuRow {
                label: "Close Tabs to the Right",
                shortcut: None,
                enabled: can_close_right,
                action: TabContextAction::CloseToRight,
            },
        ]);

        let menu_w = 236.0_f32;
        let pad_x = 6.0_f32;
        let pad_y = 6.0_f32;
        let row_h = 26.0_f32;
        let divider_h = 9.0_f32;
        let color_row_h = 30.0_f32;

        let total_rows: usize = sections.iter().map(Vec::len).sum();
        let divider_count = sections.len().saturating_sub(1);
        let color_section_h = if !is_usage {
            divider_h + color_row_h
        } else {
            0.0
        };
        let menu_h = pad_y * 2.0
            + (total_rows as f32) * row_h
            + (divider_count as f32) * divider_h
            + color_section_h;

        let min_x = bounds.min.x + 6.0;
        let min_y = bounds.min.y + 6.0;
        let max_x = (bounds.max.x - menu_w - 6.0).max(min_x);
        let max_y = (bounds.max.y - menu_h - 6.0).max(min_y);
        let menu_pos = Pos2::new(raw_pos.x.clamp(min_x, max_x), raw_pos.y.clamp(min_y, max_y));

        let menu_bg = Color32::from_rgb(
            colors.terminal_bg.r().saturating_add(4),
            colors.terminal_bg.g().saturating_add(5),
            colors.terminal_bg.b().saturating_add(6),
        );
        let row_hover_bg = Color32::from_rgb(
            menu_bg.r().saturating_add(12),
            menu_bg.g().saturating_add(14),
            menu_bg.b().saturating_add(16),
        );
        let disabled_text = colors.muted_text.gamma_multiply(0.45);
        let label_font = FontId::new(11.5, FontFamily::Monospace);
        let shortcut_font = FontId::new(10.5, FontFamily::Monospace);

        let mut triggered_action: Option<TabContextAction> = None;
        let mut menu_rect = Rect::from_min_size(menu_pos, Vec2::new(menu_w, menu_h));

        let area_frame = egui::Frame {
            fill: menu_bg,
            stroke: Stroke::new(1.0_f32, colors.border),
            corner_radius: egui::CornerRadius::same(6),
            inner_margin: Margin::same(0),
            outer_margin: Margin::same(0),
            shadow: egui::Shadow::NONE,
        };

        egui::Area::new(egui::Id::new("tab_context_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .interactable(true)
            .show(ctx, |ui| {
                area_frame.show(ui, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(menu_w, menu_h), Sense::hover());
                    menu_rect = rect;
                    let painter = ui.painter_at(rect);
                    let mut y = rect.min.y + pad_y;

                    for (sec_idx, section) in sections.iter().enumerate() {
                        if sec_idx > 0 {
                            let line_y = y + (divider_h * 0.5).floor() + 0.5;
                            painter.line_segment(
                                [
                                    Pos2::new(rect.min.x + 1.0, line_y),
                                    Pos2::new(rect.max.x - 1.0, line_y),
                                ],
                                Stroke::new(1.0_f32, colors.border),
                            );
                            y += divider_h;
                        }

                        for (row_idx, row) in section.iter().enumerate() {
                            let row_rect = Rect::from_min_size(
                                Pos2::new(rect.min.x + pad_x, y),
                                Vec2::new(menu_w - pad_x * 2.0, row_h),
                            );
                            let resp = ui.interact(
                                row_rect,
                                ui.make_persistent_id(("tab_ctx_row", sec_idx, row_idx)),
                                if row.enabled {
                                    Sense::click()
                                } else {
                                    Sense::hover()
                                },
                            );

                            if row.enabled && resp.hovered() {
                                painter.rect_filled(
                                    row_rect,
                                    egui::CornerRadius::same(4),
                                    row_hover_bg,
                                );
                                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                            }

                            let text_color = if row.enabled {
                                colors.header_text
                            } else {
                                disabled_text
                            };
                            painter.text(
                                Pos2::new(row_rect.min.x + 8.0, row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                row.label,
                                label_font.clone(),
                                text_color,
                            );

                            if let Some(shortcut) = row.shortcut {
                                painter.text(
                                    Pos2::new(row_rect.max.x - 8.0, row_rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    shortcut,
                                    shortcut_font.clone(),
                                    if row.enabled {
                                        colors.muted_text
                                    } else {
                                        disabled_text
                                    },
                                );
                            }

                            if row.enabled && resp.clicked() {
                                triggered_action = Some(row.action);
                            }

                            y += row_h;
                        }
                    }

                    if !is_usage {
                        let line_y = y + (divider_h * 0.5).floor() + 0.5;
                        painter.line_segment(
                            [
                                Pos2::new(rect.min.x + 1.0, line_y),
                                Pos2::new(rect.max.x - 1.0, line_y),
                            ],
                            Stroke::new(1.0_f32, colors.border),
                        );
                        y += divider_h;

                        let inner_left = rect.min.x + pad_x + 6.0;
                        let inner_w = menu_w - pad_x * 2.0 - 12.0;
                        let slot_w = inner_w / (TabDotColor::ALL.len() as f32);
                        let center_y = y + color_row_h * 0.5;

                        for (dot_idx, choice) in TabDotColor::ALL.iter().copied().enumerate() {
                            let center = Pos2::new(
                                inner_left + slot_w * (dot_idx as f32 + 0.5),
                                center_y,
                            );
                            let hit_rect =
                                Rect::from_center_size(center, Vec2::new(22.0, 22.0));
                            let resp = ui.interact(
                                hit_rect,
                                ui.make_persistent_id(("tab_ctx_dot", dot_idx)),
                                Sense::click(),
                            );

                            let fill = choice
                                .map(TabDotColor::color32)
                                .unwrap_or(colors.muted_text);
                            painter.circle_filled(center, 5.5, fill);

                            if current_dot_color == choice {
                                painter.circle_stroke(
                                    center,
                                    8.5,
                                    Stroke::new(1.5_f32, colors.header_text),
                                );
                            } else if resp.hovered() {
                                painter.circle_stroke(
                                    center,
                                    8.5,
                                    Stroke::new(1.0_f32, colors.muted_text),
                                );
                            }

                            if resp.hovered() {
                                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                triggered_action = Some(TabContextAction::SetDotColor(choice));
                            }
                        }
                    }
                });
            });

        if let Some(action) = triggered_action {
            self.tab_context_menu = None;
            match action {
                TabContextAction::SplitRight => {
                    self.active_tab = tab_idx;
                    if let Err(err) = self.split_active_pane(ctx, SplitDirection::Vertical) {
                        self.last_error = Some(err.to_string());
                    }
                }
                TabContextAction::SplitDown => {
                    self.active_tab = tab_idx;
                    if let Err(err) = self.split_active_pane(ctx, SplitDirection::Horizontal) {
                        self.last_error = Some(err.to_string());
                    }
                }
                TabContextAction::MoveToSplitRight => {
                    self.dock_tab_into_active_split(ctx, tab_idx, SplitDirection::Vertical);
                }
                TabContextAction::MoveToSplitDown => {
                    self.dock_tab_into_active_split(ctx, tab_idx, SplitDirection::Horizontal);
                }
                TabContextAction::Rename => {
                    self.start_rename_tab(ctx, tab_idx);
                }
                TabContextAction::Duplicate => {
                    if let Err(err) = self.duplicate_tab(ctx, tab_idx) {
                        self.last_error = Some(err.to_string());
                    }
                }
                TabContextAction::TogglePin => {
                    self.toggle_pin_tab(ctx, tab_idx);
                }
                TabContextAction::MoveLeft => {
                    self.move_tab(ctx, tab_idx, -1);
                }
                TabContextAction::MoveRight => {
                    self.move_tab(ctx, tab_idx, 1);
                }
                TabContextAction::Close => {
                    self.close_tab(ctx, tab_idx);
                }
                TabContextAction::CloseOthers => {
                    self.close_other_tabs(ctx, tab_idx);
                }
                TabContextAction::CloseToRight => {
                    self.close_tabs_to_right(ctx, tab_idx);
                }
                TabContextAction::SetDotColor(color) => {
                    if let Some(tab) = self.tabs.get_mut(tab_idx) {
                        tab.dot_color = color;
                    }
                }
            }
            ctx.request_repaint();
            return;
        }

        if !just_opened {
            let clicked_outside = ctx.input(|i| {
                i.pointer.any_pressed()
                    && i.pointer
                        .interact_pos()
                        .map(|p| !menu_rect.contains(p))
                        .unwrap_or(true)
            });
            if clicked_outside {
                self.tab_context_menu = None;
                ctx.request_repaint();
            }
        }
    }

    fn render_pane_context_menu(&mut self, ctx: &Context, bounds: Rect, colors: &UiColors) {
        let Some(menu_state) = self.pane_context_menu.as_mut() else {
            return;
        };
        let tab_idx = menu_state.tab_idx;
        let pane_id = menu_state.pane_id;
        let raw_pos = menu_state.pos;
        let just_opened = menu_state.just_opened;
        menu_state.just_opened = false;

        let has_selection = match self.tabs.get(tab_idx) {
            Some(tab) => match &tab.kind {
                TabKind::Terminal { root_pane, .. } => match root_pane.find_pane(pane_id) {
                    Some(pane) => pane.selection.is_some(),
                    None => {
                        self.pane_context_menu = None;
                        return;
                    }
                },
                TabKind::Usage => {
                    self.pane_context_menu = None;
                    return;
                }
            },
            None => {
                self.pane_context_menu = None;
                return;
            }
        };

        let copy_kb = self
            .config
            .keybindings
            .get(ShortcutAction::Copy)
            .display_label();
        let paste_kb = self
            .config
            .keybindings
            .get(ShortcutAction::Paste)
            .display_label();
        let split_v_kb = self
            .config
            .keybindings
            .get(ShortcutAction::SplitVertical)
            .display_label();
        let split_h_kb = self
            .config
            .keybindings
            .get(ShortcutAction::SplitHorizontal)
            .display_label();

        struct MenuRow<'a> {
            label: &'a str,
            shortcut: Option<&'a str>,
            enabled: bool,
            action: PaneContextAction,
        }

        let sections: [Vec<MenuRow<'_>>; 3] = [
            vec![
                MenuRow {
                    label: "Copy",
                    shortcut: Some(&copy_kb),
                    enabled: has_selection,
                    action: PaneContextAction::Copy,
                },
                MenuRow {
                    label: "Paste",
                    shortcut: Some(&paste_kb),
                    enabled: true,
                    action: PaneContextAction::Paste,
                },
            ],
            vec![
                MenuRow {
                    label: "Split Right",
                    shortcut: Some(&split_v_kb),
                    enabled: true,
                    action: PaneContextAction::SplitRight,
                },
                MenuRow {
                    label: "Split Down",
                    shortcut: Some(&split_h_kb),
                    enabled: true,
                    action: PaneContextAction::SplitDown,
                },
                MenuRow {
                    label: "Close Pane",
                    shortcut: None,
                    enabled: true,
                    action: PaneContextAction::ClosePane,
                },
            ],
            vec![MenuRow {
                label: "Clear Terminal",
                shortcut: Some("Ctrl+L"),
                enabled: true,
                action: PaneContextAction::ClearTerminal,
            }],
        ];

        let menu_w = 240.0_f32;
        let pad_x = 6.0_f32;
        let pad_y = 6.0_f32;
        let row_h = 26.0_f32;
        let divider_h = 9.0_f32;

        let total_rows: usize = sections.iter().map(Vec::len).sum();
        let divider_count = sections.len().saturating_sub(1);
        let menu_h =
            pad_y * 2.0 + (total_rows as f32) * row_h + (divider_count as f32) * divider_h;

        let min_x = bounds.min.x + 6.0;
        let min_y = bounds.min.y + 6.0;
        let max_x = (bounds.max.x - menu_w - 6.0).max(min_x);
        let max_y = (bounds.max.y - menu_h - 6.0).max(min_y);
        let menu_pos = Pos2::new(raw_pos.x.clamp(min_x, max_x), raw_pos.y.clamp(min_y, max_y));

        let menu_bg = Color32::from_rgb(
            colors.terminal_bg.r().saturating_add(4),
            colors.terminal_bg.g().saturating_add(5),
            colors.terminal_bg.b().saturating_add(6),
        );
        let row_hover_bg = Color32::from_rgb(
            menu_bg.r().saturating_add(12),
            menu_bg.g().saturating_add(14),
            menu_bg.b().saturating_add(16),
        );
        let disabled_text = colors.muted_text.gamma_multiply(0.45);
        let label_font = FontId::new(11.5, FontFamily::Monospace);
        let shortcut_font = FontId::new(10.5, FontFamily::Monospace);

        let mut triggered_action: Option<PaneContextAction> = None;
        let mut menu_rect = Rect::from_min_size(menu_pos, Vec2::new(menu_w, menu_h));

        let area_frame = egui::Frame {
            fill: menu_bg,
            stroke: Stroke::new(1.0_f32, colors.border),
            corner_radius: egui::CornerRadius::same(6),
            inner_margin: Margin::same(0),
            outer_margin: Margin::same(0),
            shadow: egui::Shadow::NONE,
        };

        egui::Area::new(egui::Id::new("pane_context_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .interactable(true)
            .show(ctx, |ui| {
                area_frame.show(ui, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(menu_w, menu_h), Sense::hover());
                    menu_rect = rect;
                    let painter = ui.painter_at(rect);
                    let mut y = rect.min.y + pad_y;

                    for (sec_idx, section) in sections.iter().enumerate() {
                        if sec_idx > 0 {
                            let line_y = y + (divider_h * 0.5).floor() + 0.5;
                            painter.line_segment(
                                [
                                    Pos2::new(rect.min.x + 1.0, line_y),
                                    Pos2::new(rect.max.x - 1.0, line_y),
                                ],
                                Stroke::new(1.0_f32, colors.border),
                            );
                            y += divider_h;
                        }

                        for (row_idx, row) in section.iter().enumerate() {
                            let row_rect = Rect::from_min_size(
                                Pos2::new(rect.min.x + pad_x, y),
                                Vec2::new(menu_w - pad_x * 2.0, row_h),
                            );
                            let resp = ui.interact(
                                row_rect,
                                ui.make_persistent_id(("pane_ctx_row", sec_idx, row_idx)),
                                if row.enabled {
                                    Sense::click()
                                } else {
                                    Sense::hover()
                                },
                            );

                            if row.enabled && resp.hovered() {
                                painter.rect_filled(
                                    row_rect,
                                    egui::CornerRadius::same(4),
                                    row_hover_bg,
                                );
                                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                            }

                            let text_color = if row.enabled {
                                colors.header_text
                            } else {
                                disabled_text
                            };
                            painter.text(
                                Pos2::new(row_rect.min.x + 8.0, row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                row.label,
                                label_font.clone(),
                                text_color,
                            );

                            if let Some(shortcut) = row.shortcut {
                                painter.text(
                                    Pos2::new(row_rect.max.x - 8.0, row_rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    shortcut,
                                    shortcut_font.clone(),
                                    if row.enabled {
                                        colors.muted_text
                                    } else {
                                        disabled_text
                                    },
                                );
                            }

                            if row.enabled && resp.clicked() {
                                triggered_action = Some(row.action);
                            }

                            y += row_h;
                        }
                    }
                });
            });

        if let Some(action) = triggered_action {
            self.pane_context_menu = None;
            match action {
                PaneContextAction::Copy => {
                    if let Some(tab) = self.tabs.get_mut(tab_idx) {
                        if let TabKind::Terminal { root_pane, .. } = &mut tab.kind {
                            if let Some(pane) = root_pane.find_pane_mut(pane_id) {
                                if let Some((sel_start, sel_end)) = pane.selection.take() {
                                    pane.drag_origin = None;
                                    let copied = pane.session.extract_text(sel_start, sel_end);
                                    ctx.copy_text(copied);
                                }
                            }
                        }
                    }
                }
                PaneContextAction::Paste => {
                    if tab_idx < self.tabs.len() {
                        self.active_tab = tab_idx;
                        if let Some(tab) = self.tabs.get_mut(tab_idx) {
                            tab.set_focused_pane_id(pane_id);
                        }
                        ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    }
                }
                PaneContextAction::SplitRight => {
                    if tab_idx < self.tabs.len() {
                        self.active_tab = tab_idx;
                        if let Some(tab) = self.tabs.get_mut(tab_idx) {
                            tab.set_focused_pane_id(pane_id);
                        }
                        if let Err(err) = self.split_active_pane(ctx, SplitDirection::Vertical) {
                            self.last_error = Some(err.to_string());
                        }
                    }
                }
                PaneContextAction::SplitDown => {
                    if tab_idx < self.tabs.len() {
                        self.active_tab = tab_idx;
                        if let Some(tab) = self.tabs.get_mut(tab_idx) {
                            tab.set_focused_pane_id(pane_id);
                        }
                        if let Err(err) = self.split_active_pane(ctx, SplitDirection::Horizontal) {
                            self.last_error = Some(err.to_string());
                        }
                    }
                }
                PaneContextAction::ClosePane => {
                    self.close_pane_or_tab(ctx, tab_idx, pane_id);
                }
                PaneContextAction::ClearTerminal => {
                    if let Some(tab) = self.tabs.get_mut(tab_idx) {
                        if let TabKind::Terminal { root_pane, .. } = &mut tab.kind {
                            if let Some(pane) = root_pane.find_pane_mut(pane_id) {
                                pane.session.scroll_to_bottom();
                                pane.scroll_offset = 0;
                                pane.selection = None;
                                pane.drag_origin = None;
                                if let Err(err) = pane.session.write_bytes(b"\x0c") {
                                    self.last_error = Some(err.to_string());
                                }
                            }
                        }
                    }
                }
            }
            ctx.request_repaint();
            return;
        }

        if !just_opened {
            let clicked_outside = ctx.input(|i| {
                i.pointer.any_pressed()
                    && i.pointer
                        .interact_pos()
                        .map(|p| !menu_rect.contains(p))
                        .unwrap_or(true)
            });
            if clicked_outside {
                self.pane_context_menu = None;
                ctx.request_repaint();
            }
        }
    }

    fn render_titlebar_menu(&mut self, ctx: &Context, bounds: Rect, colors: &UiColors) {
        let Some(menu_state) = self.titlebar_menu.as_mut() else {
            return;
        };
        let anchor_rect = menu_state.anchor_rect;
        let just_opened = menu_state.just_opened;
        menu_state.just_opened = false;

        let new_tab_kb = self
            .config
            .keybindings
            .get(ShortcutAction::NewTab)
            .display_label();
        let open_usage_kb = self
            .config
            .keybindings
            .get(ShortcutAction::OpenUsage)
            .display_label();
        let open_settings_kb = self
            .config
            .keybindings
            .get(ShortcutAction::OpenSettings)
            .display_label();

        struct MenuRow<'a> {
            label: &'a str,
            shortcut: Option<&'a str>,
            action: TitlebarMenuAction,
        }

        let sections: Vec<Vec<MenuRow<'_>>> = vec![
            vec![MenuRow {
                label: "New Tab",
                shortcut: Some(&new_tab_kb),
                action: TitlebarMenuAction::NewTab,
            }],
            vec![MenuRow {
                label: "Agent Usage & Quota",
                shortcut: Some(&open_usage_kb),
                action: TitlebarMenuAction::OpenUsage,
            }],
            vec![
                MenuRow {
                    label: "Settings...",
                    shortcut: Some(&open_settings_kb),
                    action: TitlebarMenuAction::OpenSettings,
                },
                MenuRow {
                    label: "About Sack Terminal",
                    shortcut: None,
                    action: TitlebarMenuAction::About,
                },
            ],
        ];

        let menu_w = 276.0_f32;
        let pad_x = 6.0_f32;
        let pad_y = 6.0_f32;
        let row_h = 26.0_f32;
        let divider_h = 9.0_f32;

        let total_rows: usize = sections.iter().map(Vec::len).sum();
        let divider_count = sections.len().saturating_sub(1);
        let menu_h =
            pad_y * 2.0 + (total_rows as f32) * row_h + (divider_count as f32) * divider_h;

        let raw_pos = Pos2::new(anchor_rect.max.x - menu_w, anchor_rect.max.y + 4.0);
        let min_x = bounds.min.x + 6.0;
        let min_y = bounds.min.y + 6.0;
        let max_x = (bounds.max.x - menu_w - 6.0).max(min_x);
        let max_y = (bounds.max.y - menu_h - 6.0).max(min_y);
        let menu_pos = Pos2::new(raw_pos.x.clamp(min_x, max_x), raw_pos.y.clamp(min_y, max_y));

        let menu_bg = Color32::from_rgb(
            colors.terminal_bg.r().saturating_add(4),
            colors.terminal_bg.g().saturating_add(5),
            colors.terminal_bg.b().saturating_add(6),
        );
        let row_hover_bg = Color32::from_rgb(
            menu_bg.r().saturating_add(12),
            menu_bg.g().saturating_add(14),
            menu_bg.b().saturating_add(16),
        );
        let label_font = FontId::new(11.5, FontFamily::Monospace);
        let shortcut_font = FontId::new(10.5, FontFamily::Monospace);

        let mut triggered_action: Option<TitlebarMenuAction> = None;
        let mut menu_rect = Rect::from_min_size(menu_pos, Vec2::new(menu_w, menu_h));

        let area_frame = egui::Frame {
            fill: menu_bg,
            stroke: Stroke::new(1.0_f32, colors.border),
            corner_radius: egui::CornerRadius::same(6),
            inner_margin: Margin::same(0),
            outer_margin: Margin::same(0),
            shadow: egui::Shadow::NONE,
        };

        egui::Area::new(egui::Id::new("titlebar_dropdown_menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .interactable(true)
            .show(ctx, |ui| {
                area_frame.show(ui, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(menu_w, menu_h), Sense::hover());
                    menu_rect = rect;
                    let painter = ui.painter_at(rect);
                    let mut y = rect.min.y + pad_y;

                    for (sec_idx, section) in sections.iter().enumerate() {
                        if sec_idx > 0 {
                            let line_y = y + (divider_h * 0.5).floor() + 0.5;
                            painter.line_segment(
                                [
                                    Pos2::new(rect.min.x + 1.0, line_y),
                                    Pos2::new(rect.max.x - 1.0, line_y),
                                ],
                                Stroke::new(1.0_f32, colors.border),
                            );
                            y += divider_h;
                        }

                        for (row_idx, row) in section.iter().enumerate() {
                            let row_rect = Rect::from_min_size(
                                Pos2::new(rect.min.x + pad_x, y),
                                Vec2::new(menu_w - pad_x * 2.0, row_h),
                            );
                            let resp = ui.interact(
                                row_rect,
                                ui.make_persistent_id(("titlebar_menu_row", sec_idx, row_idx)),
                                Sense::click(),
                            );

                            if resp.hovered() {
                                painter.rect_filled(
                                    row_rect,
                                    egui::CornerRadius::same(4),
                                    row_hover_bg,
                                );
                                ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                            }

                            painter.text(
                                Pos2::new(row_rect.min.x + 8.0, row_rect.center().y),
                                egui::Align2::LEFT_CENTER,
                                row.label,
                                label_font.clone(),
                                colors.header_text,
                            );

                            if let Some(shortcut) = row.shortcut {
                                painter.text(
                                    Pos2::new(row_rect.max.x - 8.0, row_rect.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    shortcut,
                                    shortcut_font.clone(),
                                    colors.muted_text,
                                );
                            }

                            if resp.clicked() {
                                triggered_action = Some(row.action);
                            }

                            y += row_h;
                        }
                    }
                });
            });

        if let Some(action) = triggered_action {
            self.titlebar_menu = None;
            match action {
                TitlebarMenuAction::NewTab => {
                    let (rows, cols) = self.last_canvas_size;
                    if let Err(err) = self.spawn_tab(ctx, rows, cols) {
                        self.last_error = Some(err.to_string());
                    }
                }
                TitlebarMenuAction::OpenUsage => {
                    self.open_or_focus_usage_tab(ctx);
                }
                TitlebarMenuAction::OpenSettings => {
                    self.about_open = false;
                    self.settings_open = true;
                    self.listening_shortcut = None;
                    self.shortcut_notice = None;
                }
                TitlebarMenuAction::About => {
                    self.settings_open = false;
                    self.listening_shortcut = None;
                    self.shortcut_notice = None;
                    self.about_open = true;
                }
            }
            ctx.request_repaint();
            return;
        }

        // Ignore pointer presses on the anchor button so its click handler can toggle cleanly.
        if !just_opened {
            let clicked_outside = ctx.input(|i| {
                i.pointer.any_pressed()
                    && i.pointer
                        .interact_pos()
                        .map(|p| !menu_rect.contains(p) && !anchor_rect.contains(p))
                        .unwrap_or(true)
            });
            if clicked_outside {
                self.titlebar_menu = None;
                ctx.request_repaint();
            }
        }
    }

    fn handle_window_resize_borders(ctx: &Context, full_rect: Rect) {
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if is_maximized {
            return;
        }

        let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
            return;
        };

        let margin = 5.0;
        let corner = 10.0;

        let near_left = pos.x <= full_rect.min.x + margin;
        let near_right = pos.x >= full_rect.max.x - margin;
        let near_top = pos.y <= full_rect.min.y + margin;
        let near_bottom = pos.y >= full_rect.max.y - margin;

        if !(near_left || near_right || near_top || near_bottom) {
            return;
        }

        let in_left_corner = pos.x <= full_rect.min.x + corner;
        let in_right_corner = pos.x >= full_rect.max.x - corner;
        let in_top_corner = pos.y <= full_rect.min.y + corner;
        let in_bottom_corner = pos.y >= full_rect.max.y - corner;

        let dir_and_cursor = if (near_top && in_left_corner) || (near_left && in_top_corner) {
            Some((egui::ResizeDirection::NorthWest, CursorIcon::ResizeNwSe))
        } else if (near_top && in_right_corner) || (near_right && in_top_corner) {
            Some((egui::ResizeDirection::NorthEast, CursorIcon::ResizeNeSw))
        } else if (near_bottom && in_left_corner) || (near_left && in_bottom_corner) {
            Some((egui::ResizeDirection::SouthWest, CursorIcon::ResizeNeSw))
        } else if (near_bottom && in_right_corner) || (near_right && in_bottom_corner) {
            Some((egui::ResizeDirection::SouthEast, CursorIcon::ResizeNwSe))
        } else if near_left {
            Some((egui::ResizeDirection::West, CursorIcon::ResizeHorizontal))
        } else if near_right {
            Some((egui::ResizeDirection::East, CursorIcon::ResizeHorizontal))
        } else if near_top {
            Some((egui::ResizeDirection::North, CursorIcon::ResizeVertical))
        } else if near_bottom {
            Some((egui::ResizeDirection::South, CursorIcon::ResizeVertical))
        } else {
            None
        };

        if let Some((direction, cursor)) = dir_and_cursor {
            ctx.set_cursor_icon(cursor);
            let primary_pressed =
                ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
            if primary_pressed {
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
            }
        }
    }

    fn render_terminal_canvas(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        canvas_rect: Rect,
        colors: &UiColors,
    ) {
        let painter = ui.painter_at(canvas_rect);
        painter.rect_filled(canvas_rect, 0.0, colors.terminal_bg);

        if self.tabs.is_empty() {
            let empty_font = FontId::new(13.0, FontFamily::Monospace);
            let empty_msg = Self::truncate_with_ellipsis(
                ui,
                "No active terminal sessions. Press Ctrl+T or click '+' to open a terminal.",
                &empty_font,
                (canvas_rect.width() - 24.0).max(20.0),
            );
            painter.text(
                canvas_rect.center(),
                egui::Align2::CENTER_CENTER,
                empty_msg,
                empty_font,
                colors.muted_text,
            );
            return;
        }

        let is_usage_active = self
            .tabs
            .get(self.active_tab)
            .map(|t| t.is_usage())
            .unwrap_or(false);

        if is_usage_active {
            let now = Instant::now();
            let mut rows: Vec<SessionUsageRow> = Vec::new();
            let mut has_active_agy = false;
            for (tab_idx, tab) in self.tabs.iter().enumerate() {
                if let TabKind::Terminal { root_pane, .. } = &tab.kind {
                    let pane_ids = root_pane.all_pane_ids();
                    let total_splits = pane_ids.len();
                    for (split_idx, pane_id) in pane_ids.into_iter().enumerate() {
                        if let Some(pane) = root_pane.find_pane(pane_id) {
                            if pane.last_alive {
                                if let Some(ref ag) = pane.detected_agent {
                                    let lower = ag.to_ascii_lowercase();
                                    if lower.contains("agy") || lower.contains("antigravity") {
                                        has_active_agy = true;
                                    }
                                }
                            }
                            let base_name = if let Some(ref custom) = tab.custom_title {
                                custom.clone()
                            } else if let Some(ref agent) = pane.detected_agent {
                                format!("{agent} {}", tab.num)
                            } else {
                                format!("Terminal {}", tab.num)
                            };
                            let label = if total_splits > 1 {
                                format!("{base_name} [split {}/{total_splits}]", split_idx + 1)
                            } else {
                                base_name
                            };
                            let (last_iter_tokens, iter_active) =
                                self.usage_tracker.pane_last_iter_tokens(pane_id);
                            rows.push(SessionUsageRow {
                                tab_index: tab_idx,
                                pane_id,
                                label,
                                is_agent: pane.detected_agent.is_some(),
                                is_alive: pane.last_alive,
                                last_iter_tokens,
                                iter_active,
                                total_tokens: self.usage_tracker.pane_tokens(pane_id),
                                burn_rate_per_min: self.usage_tracker.pane_burn_rate(pane_id, now),
                            });
                        }
                    }
                }
            }

            let action = render_usage_tab(
                ui,
                canvas_rect,
                colors,
                &self.usage_tracker,
                &rows,
                has_active_agy,
            );
            match action {
                UsageUiAction::None => {}
                UsageUiAction::RefreshAgyUsage => {
                    self.send_refresh_usage_to_agy(ctx);
                }
                UsageUiAction::ResetSession => {
                    self.usage_tracker.reset_session();
                    ctx.request_repaint();
                }
                UsageUiAction::FocusSession { tab_index, pane_id } => {
                    if tab_index < self.tabs.len() {
                        self.active_tab = tab_index;
                        if let Some(tab) = self.tabs.get_mut(tab_index) {
                            tab.set_focused_pane_id(pane_id);
                        }
                        ctx.request_repaint();
                    }
                }
            }
            ctx.request_repaint_after(Duration::from_secs(2));
            return;
        }

        let font_size = AppConfig::clamp_font_size(self.config.font_size);
        let font_id = FontId::new(font_size, FontFamily::Monospace);

        let (char_width, line_height) = ui.fonts(|f| {
            let cw = f
                .glyph_width(&font_id, ' ')
                .max(f.glyph_width(&font_id, 'M'))
                .max(1.0);
            let lh = f.row_height(&font_id).max((font_size * 1.3).round());
            (cw, lh)
        });

        let Some(active_tab) = self.tabs.get_mut(self.active_tab) else {
            return;
        };
        let tab_num = active_tab.num;
        let tab_custom_title = active_tab.custom_title.clone();
        let TabKind::Terminal {
            root_pane,
            focused_pane_id,
        } = &mut active_tab.kind
        else {
            return;
        };

        let mut pane_rects = Vec::new();
        root_pane.compute_layout(canvas_rect, &mut pane_rects);

        let is_split = pane_rects.len() > 1;
        let focused_id = *focused_pane_id;
        let mut set_focused_pane: Option<PaneId> = None;
        let mut open_pane_menu: Option<(PaneId, Pos2)> = None;
        let mut close_pane_target: Option<PaneId> = None;
        let mut font_zoom_delta: Option<f32> = None;

        for (pane_id, p_rect) in pane_rects {
            let is_focused = pane_id == focused_id;
            if let Some(pane) = root_pane.find_pane_mut(pane_id) {
                let pane_title = if is_split {
                    if let Some(ref agent) = pane.detected_agent {
                        format!("{agent} {}", pane.id.0)
                    } else if pane.id.0 == tab_num {
                        tab_custom_title
                            .clone()
                            .unwrap_or_else(|| format!("Terminal {}", pane.id.0))
                    } else {
                        format!("Terminal {}", pane.id.0)
                    }
                } else {
                    String::new()
                };
                ui.with_clip_rect(p_rect, |pane_ui| {
                    Self::render_single_pane(
                        pane_ui,
                        ctx,
                        p_rect,
                        pane,
                        is_focused,
                        is_split,
                        &pane_title,
                        colors,
                        &self.config.theme,
                        &font_id,
                        char_width,
                        line_height,
                        &mut set_focused_pane,
                        &mut open_pane_menu,
                        &mut close_pane_target,
                        &mut font_zoom_delta,
                        &mut self.last_error,
                        &mut self.last_canvas_size,
                    );
                });
            }
        }

        let divider_painter = ui.painter_at(canvas_rect);
        root_pane.draw_dividers(canvas_rect, &divider_painter, colors.border);

        if let Some(delta) = font_zoom_delta {
            self.config.adjust_font_size(delta);
            ctx.request_repaint();
        }

        if let Some(pane_to_close) = close_pane_target {
            self.close_pane_or_tab(ctx, self.active_tab, pane_to_close);
        } else if let Some((menu_pane_id, menu_pos)) = open_pane_menu {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                tab.set_focused_pane_id(menu_pane_id);
            }
            self.editing_tab = None;
            self.tab_context_menu = None;
            self.titlebar_menu = None;
            self.pane_context_menu = Some(PaneContextMenu {
                tab_idx: self.active_tab,
                pane_id: menu_pane_id,
                pos: menu_pos,
                just_opened: true,
            });
            ctx.request_repaint();
        } else if let Some(new_focus) = set_focused_pane {
            if let Some(tab) = self.tabs.get_mut(self.active_tab) {
                tab.set_focused_pane_id(new_focus);
                ctx.request_repaint();
            }
        }
    }

    fn render_single_pane(
        ui: &mut egui::Ui,
        ctx: &Context,
        pane_rect: Rect,
        pane: &mut TerminalPane,
        is_focused: bool,
        show_header: bool,
        pane_title: &str,
        colors: &UiColors,
        palette: &ThemePalette,
        font_id: &FontId,
        char_width: f32,
        line_height: f32,
        set_focused_pane: &mut Option<PaneId>,
        open_pane_menu: &mut Option<(PaneId, Pos2)>,
        close_pane_target: &mut Option<PaneId>,
        font_zoom_delta: &mut Option<f32>,
        last_error: &mut Option<String>,
        last_canvas_size: &mut (u16, u16),
    ) {
        let body_rect = if show_header && pane_rect.height() > PANE_HEADER_HEIGHT + 4.0 {
            let header_rect = Rect::from_min_size(
                pane_rect.min,
                Vec2::new(pane_rect.width(), PANE_HEADER_HEIGHT),
            );
            let header_painter = ui.painter_at(header_rect);
            header_painter.rect_filled(header_rect, 0.0, colors.sidebar_bg);
            header_painter.line_segment(
                [
                    Pos2::new(header_rect.min.x, header_rect.max.y - 0.5),
                    Pos2::new(header_rect.max.x, header_rect.max.y - 0.5),
                ],
                Stroke::new(1.0, colors.border),
            );

            let btn_w = 20.0_f32;
            let btn_h = 18.0_f32;
            let btn_y = header_rect.center().y - btn_h * 0.5;
            let right_pad = 4.0_f32;
            let btn_gap = 2.0_f32;

            let close_rect = Rect::from_min_size(
                Pos2::new(header_rect.max.x - right_pad - btn_w, btn_y),
                Vec2::new(btn_w, btn_h),
            );
            let menu_rect = Rect::from_min_size(
                Pos2::new(close_rect.min.x - btn_gap - btn_w, btn_y),
                Vec2::new(btn_w, btn_h),
            );
            let hdr_body_rect = Rect::from_min_max(
                header_rect.min,
                Pos2::new((menu_rect.min.x - 2.0).max(header_rect.min.x), header_rect.max.y),
            );

            let close_resp = ui.interact(
                close_rect,
                ui.make_persistent_id(("pane_hdr_close", pane.id.0)),
                Sense::click(),
            );
            let menu_resp = ui.interact(
                menu_rect,
                ui.make_persistent_id(("pane_hdr_menu", pane.id.0)),
                Sense::click(),
            );
            let hdr_resp = ui.interact(
                hdr_body_rect,
                ui.make_persistent_id(("pane_hdr_body", pane.id.0)),
                Sense::click(),
            );

            if close_resp.hovered() || menu_resp.hovered() {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }

            if close_resp.clicked() {
                *close_pane_target = Some(pane.id);
            } else if menu_resp.clicked() {
                *set_focused_pane = Some(pane.id);
                *open_pane_menu = Some((pane.id, Pos2::new(menu_rect.min.x, header_rect.max.y + 2.0)));
            } else if hdr_resp.clicked() {
                *set_focused_pane = Some(pane.id);
            } else if hdr_resp.secondary_clicked() {
                *set_focused_pane = Some(pane.id);
                let pos = ctx
                    .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
                    .unwrap_or_else(|| Pos2::new(menu_rect.min.x, header_rect.max.y + 2.0));
                *open_pane_menu = Some((pane.id, pos));
            }

            if is_focused {
                let tri_size = 7.0_f32;
                let tl = header_rect.min;
                header_painter.add(egui::Shape::convex_polygon(
                    vec![
                        tl,
                        Pos2::new(tl.x + tri_size, tl.y),
                        Pos2::new(tl.x, tl.y + tri_size),
                    ],
                    colors.accent,
                    Stroke::NONE,
                ));
            }

            let title_x = header_rect.min.x + 11.0;
            let max_title_w = (hdr_body_rect.max.x - title_x - 4.0).max(0.0);
            if max_title_w > 8.0 {
                let title_font = FontId::new(11.0, FontFamily::Proportional);
                let display_title =
                    Self::truncate_with_ellipsis(ui, pane_title, &title_font, max_title_w);
                let title_color = if is_focused {
                    colors.header_text
                } else {
                    colors.muted_text
                };
                header_painter.text(
                    Pos2::new(title_x, header_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    display_title,
                    title_font,
                    title_color,
                );
            }

            if menu_resp.hovered() {
                header_painter.rect_filled(menu_rect, 3.0, colors.row_hover_bg);
            }
            let menu_icon_color = if menu_resp.hovered() || is_focused {
                colors.header_text
            } else {
                colors.muted_text
            };
            let mc = menu_rect.center();
            for dy in [-3.5_f32, 0.0, 3.5] {
                header_painter.circle_filled(Pos2::new(mc.x, mc.y + dy), 1.05, menu_icon_color);
            }

            if close_resp.hovered() {
                header_painter.rect_filled(close_rect, 3.0, colors.row_hover_bg);
            }
            let close_icon_color = if close_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            };
            let cc = close_rect.center();
            let d = 3.2_f32;
            let close_stroke = Stroke::new(1.2, close_icon_color);
            header_painter.line_segment(
                [Pos2::new(cc.x - d, cc.y - d), Pos2::new(cc.x + d, cc.y + d)],
                close_stroke,
            );
            header_painter.line_segment(
                [Pos2::new(cc.x + d, cc.y - d), Pos2::new(cc.x - d, cc.y + d)],
                close_stroke,
            );

            Rect::from_min_max(Pos2::new(pane_rect.min.x, header_rect.max.y), pane_rect.max)
        } else {
            pane_rect
        };

        let painter = ui.painter_at(body_rect);
        painter.rect_filled(body_rect, 0.0, colors.terminal_bg);

        let content_id = ui.make_persistent_id(("pane_content_body", pane.id.0));
        let content_resp = ui.interact(body_rect, content_id, Sense::click_and_drag());

        let inner_padding = 6.0;
        let inner_rect = body_rect.shrink(inner_padding);
        let available_width = inner_rect.width();
        let available_height = inner_rect.height();

        if available_width < char_width * 10.0 || available_height < line_height * 2.0 {
            return;
        }

        let calc_cols = ((available_width / char_width).floor() as u16).max(10);
        let calc_rows = ((available_height / line_height).floor() as u16).max(2);
        if is_focused {
            *last_canvas_size = (calc_rows, calc_cols);
        }

        let target_size = (calc_rows, calc_cols);
        let now = Instant::now();

        if !pane.initial_resize_done {
            pane.initial_resize_done = true;
            pane.applied_pty_size = target_size;
            pane.pending_pty_resize = None;
            if let Err(err) = pane.session.resize(calc_rows, calc_cols) {
                *last_error = Some(err.to_string());
            }
        } else if target_size != pane.applied_pty_size {
            match pane.pending_pty_resize {
                Some((pending_size, changed_at)) if pending_size == target_size => {
                    if now.duration_since(changed_at) >= RESIZE_DEBOUNCE {
                        pane.pending_pty_resize = None;
                        pane.applied_pty_size = target_size;
                        if let Err(err) = pane.session.resize(calc_rows, calc_cols) {
                            *last_error = Some(err.to_string());
                        }
                    } else {
                        ctx.request_repaint_after(
                            RESIZE_DEBOUNCE.saturating_sub(now.duration_since(changed_at)),
                        );
                    }
                }
                _ => {
                    pane.pending_pty_resize = Some((target_size, now));
                    ctx.request_repaint_after(RESIZE_DEBOUNCE);
                }
            }
        } else {
            pane.pending_pty_resize = None;
        }

        if content_resp.hovered() {
            let ctrl_held = ctx.input(|i| i.modifiers.ctrl);
            if ctrl_held {
                let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
                let raw_zoom = ctx.input(|i| i.zoom_delta());
                if scroll_y.abs() > 0.5 {
                    let step = if scroll_y > 0.0 { 1.0 } else { -1.0 };
                    *font_zoom_delta = Some(step);
                } else if (raw_zoom - 1.0).abs() > 0.02 {
                    let step = if raw_zoom > 1.0 { 0.5 } else { -0.5 };
                    *font_zoom_delta = Some(step);
                }
            } else {
                let scroll_delta_y = ctx.input(|i| i.smooth_scroll_delta.y);
                if scroll_delta_y.abs() > 0.5 {
                    let raw_steps = (scroll_delta_y / line_height).round() as isize;
                    let lines = if raw_steps != 0 {
                        raw_steps * 3
                    } else if scroll_delta_y > 0.0 {
                        3
                    } else {
                        -3
                    };
                    pane.session.scroll_by(lines);
                    ctx.request_repaint();
                }
            }
        }

        pane.scroll_offset = pane.session.scroll_offset();

        let grid_arc = Arc::clone(pane.session.grid());
        let Ok(grid) = grid_arc.lock() else {
            return;
        };

        let scrollback = grid.scrollback_rows();
        let screen = grid.screen_rows();
        let total_scrollback = scrollback.len();
        pane.scroll_offset = pane.scroll_offset.min(total_scrollback);

        let visible_rows = usize::from(calc_rows);
        let visible_cols = usize::from(calc_cols);
        let effective_rows = if pane.scroll_offset == 0 {
            visible_rows.min(screen.len())
        } else {
            visible_rows
        };
        let total_lines = total_scrollback + screen.len();
        let end_line = total_lines.saturating_sub(pane.scroll_offset);
        let start_line = end_line.saturating_sub(effective_rows);

        let screen_to_grid_pos = |pos: Pos2| -> GridPos {
            let max_vis_row = effective_rows.saturating_sub(1);
            let max_vis_col = visible_cols.saturating_sub(1);
            let rel_y = (pos.y - inner_rect.min.y).max(0.0);
            let rel_x = (pos.x - inner_rect.min.x).max(0.0);
            let vis_row = ((rel_y / line_height).floor() as usize).clamp(0, max_vis_row);
            let vis_col = ((rel_x / char_width).floor() as usize).clamp(0, max_vis_col);
            let abs_row = (start_line + vis_row).min(total_lines.saturating_sub(1));
            GridPos::new(abs_row, vis_col)
        };

        // Botón izquierdo (Primary): inicio de selección, actualización al arrastrar y limpieza en clic simple
        let primary_pressed_here = content_resp.hovered()
            && ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
        if primary_pressed_here {
            *set_focused_pane = Some(pane.id);
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                pane.drag_origin = Some(screen_to_grid_pos(pos));
                pane.selection = None;
            }
        }

        if content_resp.dragged_by(egui::PointerButton::Primary) {
            *set_focused_pane = Some(pane.id);
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                let current_pos = screen_to_grid_pos(pos);
                let origin = *pane.drag_origin.get_or_insert(current_pos);
                pane.selection = Some((origin, current_pos));
                ctx.request_repaint();
            }
        } else if content_resp.clicked_by(egui::PointerButton::Primary) {
            *set_focused_pane = Some(pane.id);
            pane.selection = None;
            pane.drag_origin = None;
            ctx.request_repaint();
        }

        if ctx.input(|i| i.pointer.button_released(egui::PointerButton::Primary)) {
            pane.drag_origin = None;
        }

        if content_resp.clicked_by(egui::PointerButton::Secondary) {
            *set_focused_pane = Some(pane.id);
            let menu_pos = ctx
                .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
                .unwrap_or(pane_rect.center());
            *open_pane_menu = Some((pane.id, menu_pos));
            ctx.request_repaint();
        }

        let normalized_selection = pane.selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
        let selection_bg_color = Color32::from_rgba_unmultiplied(
            colors.accent.r(),
            colors.accent.g(),
            colors.accent.b(),
            60,
        );

        let grid_painter = painter.with_clip_rect(inner_rect);
        let mut run_text = String::with_capacity(visible_cols);
        let to_fg_color = |rgb: [u8; 3]| -> Color32 {
            let base = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
            if is_focused {
                base
            } else {
                base.gamma_multiply(0.78)
            }
        };

        for (vis_row_idx, abs_line_idx) in (start_line..end_line).enumerate() {
            let row_cells: Option<&[Cell]> = if abs_line_idx < total_scrollback {
                scrollback.get(abs_line_idx).map(Vec::as_slice)
            } else {
                screen
                    .get(abs_line_idx - total_scrollback)
                    .map(Vec::as_slice)
            };

            let Some(cells) = row_cells else {
                continue;
            };

            let max_col = cells.len().min(visible_cols);
            let cells = &cells[..max_col];
            let row_y = inner_rect.min.y + (vis_row_idx as f32) * line_height;

            // 1. Pintar rectángulos de fondo agrupando celdas adyacentes
            let mut bg_run: Option<(usize, [u8; 3])> = None;
            for (col_idx, cell) in cells.iter().enumerate() {
                let (_, eff_bg) = Self::resolve_cell_colors(cell, palette);
                match (bg_run, eff_bg) {
                    (Some((_, run_rgb)), Some(cell_rgb)) if run_rgb == cell_rgb => {}
                    (Some((start_col, run_rgb)), next_bg) => {
                        let x0 = inner_rect.min.x + (start_col as f32) * char_width;
                        let x1 = inner_rect.min.x + (col_idx as f32) * char_width;
                        grid_painter.rect_filled(
                            Rect::from_min_max(
                                Pos2::new(x0, row_y),
                                Pos2::new(x1, row_y + line_height),
                            ),
                            0.0,
                            Color32::from_rgb(run_rgb[0], run_rgb[1], run_rgb[2]),
                        );
                        bg_run = next_bg.map(|rgb| (col_idx, rgb));
                    }
                    (None, Some(cell_rgb)) => {
                        bg_run = Some((col_idx, cell_rgb));
                    }
                    (None, None) => {}
                }
            }
            if let Some((start_col, run_rgb)) = bg_run {
                let x0 = inner_rect.min.x + (start_col as f32) * char_width;
                let x1 = inner_rect.min.x + (cells.len() as f32) * char_width;
                grid_painter.rect_filled(
                    Rect::from_min_max(
                        Pos2::new(x0, row_y),
                        Pos2::new(x1, row_y + line_height),
                    ),
                    0.0,
                    Color32::from_rgb(run_rgb[0], run_rgb[1], run_rgb[2]),
                );
            }

            // 1.5. Resaltado semitransparente de selección detrás de las celdas seleccionadas
            if let Some((sel_start, sel_end)) = normalized_selection {
                if abs_line_idx >= sel_start.row && abs_line_idx <= sel_end.row {
                    let max_vis_col = visible_cols.saturating_sub(1);
                    let col_start = if abs_line_idx == sel_start.row {
                        sel_start.col.min(max_vis_col)
                    } else {
                        0
                    };
                    let col_end = if abs_line_idx == sel_end.row {
                        sel_end.col.min(max_vis_col)
                    } else {
                        max_vis_col
                    };
                    if col_start <= col_end {
                        let x0 = inner_rect.min.x + (col_start as f32) * char_width;
                        let x1 = inner_rect.min.x + ((col_end + 1) as f32) * char_width;
                        grid_painter.rect_filled(
                            Rect::from_min_max(
                                Pos2::new(x0, row_y),
                                Pos2::new(x1, row_y + line_height),
                            ),
                            0.0,
                            selection_bg_color,
                        );
                    }
                }
            }

            // 2. Pintar runs de texto respetando la paleta de colores activa
            run_text.clear();
            let mut run_start_col: usize = 0;
            let mut run_fg: Option<[u8; 3]> = None;

            for (col_idx, cell) in cells.iter().enumerate() {
                let ch = if cell.ch == '\0' { ' ' } else { cell.ch };
                if ch == ' ' {
                    if let Some(fg_rgb) = run_fg.take() {
                        let x0 = inner_rect.min.x + (run_start_col as f32) * char_width;
                        grid_painter.text(
                            Pos2::new(x0, row_y),
                            egui::Align2::LEFT_TOP,
                            &run_text,
                            font_id.clone(),
                            to_fg_color(fg_rgb),
                        );
                        run_text.clear();
                    }
                    continue;
                }

                let (eff_fg, _) = Self::resolve_cell_colors(cell, palette);

                if !ch.is_ascii_graphic() {
                    if let Some(fg_rgb) = run_fg.take() {
                        let x0 = inner_rect.min.x + (run_start_col as f32) * char_width;
                        grid_painter.text(
                            Pos2::new(x0, row_y),
                            egui::Align2::LEFT_TOP,
                            &run_text,
                            font_id.clone(),
                            to_fg_color(fg_rgb),
                        );
                        run_text.clear();
                    }
                    let cell_x = inner_rect.min.x + (col_idx as f32) * char_width;
                    let mut utf8_buf = [0u8; 4];
                    let glyph_str = ch.encode_utf8(&mut utf8_buf);
                    grid_painter.text(
                        Pos2::new(cell_x, row_y),
                        egui::Align2::LEFT_TOP,
                        glyph_str,
                        font_id.clone(),
                        to_fg_color(eff_fg),
                    );
                    continue;
                }

                match run_fg {
                    None => {
                        run_fg = Some(eff_fg);
                        run_start_col = col_idx;
                        run_text.push(ch);
                    }
                    Some(fg_rgb) if fg_rgb == eff_fg => {
                        run_text.push(ch);
                    }
                    Some(fg_rgb) => {
                        let x0 = inner_rect.min.x + (run_start_col as f32) * char_width;
                        grid_painter.text(
                            Pos2::new(x0, row_y),
                            egui::Align2::LEFT_TOP,
                            &run_text,
                            font_id.clone(),
                            to_fg_color(fg_rgb),
                        );
                        run_text.clear();
                        run_fg = Some(eff_fg);
                        run_start_col = col_idx;
                        run_text.push(ch);
                    }
                }
            }

            if let Some(fg_rgb) = run_fg {
                let x0 = inner_rect.min.x + (run_start_col as f32) * char_width;
                grid_painter.text(
                    Pos2::new(x0, row_y),
                    egui::Align2::LEFT_TOP,
                    &run_text,
                    font_id.clone(),
                    to_fg_color(fg_rgb),
                );
            }
        }

        if pane.scroll_offset == 0 && grid.is_cursor_visible() {
            let (cur_row, cur_col) = grid.cursor_position();
            if cur_row < visible_rows && cur_col < visible_cols {
                let cur_x = inner_rect.min.x + (cur_col as f32) * char_width;
                let cur_y = inner_rect.min.y + (cur_row as f32) * line_height;
                let cursor_rect = Rect::from_min_size(
                    Pos2::new(cur_x, cur_y),
                    Vec2::new(char_width.max(7.0), line_height),
                );

                if is_focused {
                    grid_painter.rect_filled(
                        cursor_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(
                            colors.header_text.r(),
                            colors.header_text.g(),
                            colors.header_text.b(),
                            180,
                        ),
                    );
                } else {
                    grid_painter.rect_stroke(
                        cursor_rect,
                        0.0,
                        Stroke::new(
                            1.0_f32,
                            Color32::from_rgba_unmultiplied(
                                colors.header_text.r(),
                                colors.header_text.g(),
                                colors.header_text.b(),
                                95,
                            ),
                        ),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }

        // Indicador discreto de scrollback y barra mínima de 2px cuando scroll_offset > 0
        if pane.scroll_offset > 0 {
            let total_lines = (total_scrollback + screen.len()).max(1);
            let visible_ratio = (visible_rows as f32 / total_lines as f32).clamp(0.05, 1.0);
            let track_height = pane_rect.height();
            let thumb_height = (track_height * visible_ratio).max(18.0);
            let max_scroll = total_scrollback.max(1);
            let scroll_progress =
                1.0 - (pane.scroll_offset as f32 / max_scroll as f32).clamp(0.0, 1.0);
            let thumb_y = pane_rect.min.y + scroll_progress * (track_height - thumb_height);
            let thumb_rect = Rect::from_min_size(
                Pos2::new(pane_rect.max.x - 3.0, thumb_y),
                Vec2::new(2.0, thumb_height),
            );
            painter.rect_filled(thumb_rect, 1.0, colors.muted_text);

            let badge_text = format!("↑ +{} líneas", pane.scroll_offset);
            let badge_font = FontId::new(10.5, FontFamily::Monospace);
            let text_size = ui.fonts(|f| {
                f.layout_no_wrap(badge_text.clone(), badge_font.clone(), colors.header_text)
                    .size()
            });
            let badge_padding = Vec2::new(8.0, 3.0);
            let badge_rect = Rect::from_min_size(
                Pos2::new(
                    pane_rect.max.x - text_size.x - badge_padding.x * 2.0 - 12.0,
                    pane_rect.min.y + 6.0,
                ),
                text_size + badge_padding * 2.0,
            );
            let badge_id = ui.make_persistent_id(("pane_scroll_badge", pane.id.0));
            let badge_resp = ui.interact(badge_rect, badge_id, Sense::click());
            if badge_resp.hovered() {
                ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
            }
            if badge_resp.clicked() {
                pane.session.scroll_to_bottom();
                pane.scroll_offset = 0;
                ctx.request_repaint();
            }
            painter.rect_filled(badge_rect, 3.0, colors.row_hover_bg);
            painter.rect_stroke(
                badge_rect,
                3.0,
                Stroke::new(1.0_f32, colors.border),
                egui::StrokeKind::Inside,
            );
            painter.text(
                badge_rect.center(),
                egui::Align2::CENTER_CENTER,
                badge_text,
                badge_font,
                colors.accent,
            );
        }
    }

    fn resolve_cell_colors(cell: &Cell, palette: &ThemePalette) -> ([u8; 3], Option<[u8; 3]>) {
        let resolve_c = |c: Color, bold: bool, default: [u8; 3]| -> [u8; 3] {
            match c {
                Color::DefaultFg => {
                    if bold {
                        [0xF8, 0xFA, 0xFC]
                    } else {
                        default
                    }
                }
                Color::Indexed(idx) if idx < 16 => {
                    let eff = if bold && idx < 8 { idx + 8 } else { idx };
                    palette.ansi_rgb(eff as usize)
                }
                _ => c.to_rgb(bold),
            }
        };

        let raw_fg = resolve_c(cell.fg, cell.bold, palette.text_main_rgb());
        let raw_bg = cell
            .bg
            .map(|c| resolve_c(c, false, palette.terminal_bg_rgb()));

        let (mut fg_rgb, bg_rgb) = if cell.inverse {
            let inv_fg = raw_bg.unwrap_or_else(|| palette.terminal_bg_rgb());
            let inv_bg = Some(raw_fg);
            (inv_fg, inv_bg)
        } else {
            (raw_fg, raw_bg)
        };

        if cell.dim {
            fg_rgb = [
                (u16::from(fg_rgb[0]) * 65 / 100) as u8,
                (u16::from(fg_rgb[1]) * 65 / 100) as u8,
                (u16::from(fg_rgb[2]) * 65 / 100) as u8,
            ];
        }

        (fg_rgb, bg_rgb)
    }

    fn render_settings_modal(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        full_rect: Rect,
        colors: &UiColors,
    ) {
        let backdrop_color = Color32::from_rgba_unmultiplied(0, 0, 0, 145);
        ui.painter().rect_filled(full_rect, 0.0, backdrop_color);

        let modal_w = 500.0_f32.min((full_rect.width() - 40.0).max(320.0));
        let modal_h = 460.0_f32.min((full_rect.height() - 40.0).max(280.0));
        let modal_rect = Rect::from_center_size(full_rect.center(), Vec2::new(modal_w, modal_h));

        // Capture clicks outside the modal to close it, and block events inside from leaking to terminal
        let backdrop_resp = ui.interact(
            full_rect,
            ui.make_persistent_id("settings_modal_backdrop"),
            Sense::click_and_drag(),
        );
        if backdrop_resp.clicked() {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !modal_rect.contains(pos) {
                    self.settings_open = false;
                    self.listening_shortcut = None;
                    self.shortcut_notice = None;
                    ctx.request_repaint();
                    return;
                }
            }
        }

        let painter = ui.painter_at(modal_rect);
        painter.rect_filled(modal_rect, 4.0, colors.sidebar_bg);
        painter.rect_stroke(
            modal_rect,
            4.0,
            Stroke::new(1.0_f32, colors.border),
            egui::StrokeKind::Inside,
        );

        let header_h = 38.0;
        let header_rect = Rect::from_min_size(modal_rect.min, Vec2::new(modal_w, header_h));
        painter.line_segment(
            [
                Pos2::new(header_rect.min.x, header_rect.max.y),
                Pos2::new(header_rect.max.x, header_rect.max.y),
            ],
            Stroke::new(1.0_f32, colors.border),
        );

        let tab_font = FontId::new(12.0, FontFamily::Monospace);

        // Two clean sections in header: Tema & Atajos
        let tab_theme_rect = Rect::from_min_size(
            Pos2::new(header_rect.min.x + 12.0, header_rect.min.y),
            Vec2::new(76.0, header_h),
        );
        let tab_shortcuts_rect = Rect::from_min_size(
            Pos2::new(tab_theme_rect.max.x + 8.0, header_rect.min.y),
            Vec2::new(84.0, header_h),
        );

        let tab_theme_resp = ui.interact(
            tab_theme_rect,
            ui.make_persistent_id("settings_tab_theme"),
            Sense::click(),
        );
        let tab_shortcuts_resp = ui.interact(
            tab_shortcuts_rect,
            ui.make_persistent_id("settings_tab_shortcuts"),
            Sense::click(),
        );

        if tab_theme_resp.hovered() || tab_shortcuts_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
        }

        if tab_theme_resp.clicked() {
            self.settings_section = SettingsSection::Theme;
            self.listening_shortcut = None;
            self.shortcut_notice = None;
        }
        if tab_shortcuts_resp.clicked() {
            self.settings_section = SettingsSection::Shortcuts;
        }

        let is_theme_sec = self.settings_section == SettingsSection::Theme;
        painter.text(
            tab_theme_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Tema",
            tab_font.clone(),
            if is_theme_sec {
                colors.header_text
            } else if tab_theme_resp.hovered() {
                colors.file_text
            } else {
                colors.muted_text
            },
        );
        if is_theme_sec {
            painter.line_segment(
                [
                    Pos2::new(tab_theme_rect.min.x + 8.0, header_rect.max.y - 1.0),
                    Pos2::new(tab_theme_rect.max.x - 8.0, header_rect.max.y - 1.0),
                ],
                Stroke::new(2.0_f32, colors.accent),
            );
        }

        let is_shortcuts_sec = self.settings_section == SettingsSection::Shortcuts;
        painter.text(
            tab_shortcuts_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Atajos",
            tab_font,
            if is_shortcuts_sec {
                colors.header_text
            } else if tab_shortcuts_resp.hovered() {
                colors.file_text
            } else {
                colors.muted_text
            },
        );
        if is_shortcuts_sec {
            painter.line_segment(
                [
                    Pos2::new(tab_shortcuts_rect.min.x + 8.0, header_rect.max.y - 1.0),
                    Pos2::new(tab_shortcuts_rect.max.x - 8.0, header_rect.max.y - 1.0),
                ],
                Stroke::new(2.0_f32, colors.accent),
            );
        }

        // Close button (×)
        let close_rect = Rect::from_min_size(
            Pos2::new(header_rect.max.x - 36.0, header_rect.min.y),
            Vec2::new(36.0, header_h),
        );
        let close_resp = ui.interact(
            close_rect,
            ui.make_persistent_id("settings_modal_close_btn"),
            Sense::click(),
        );
        if close_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
            painter.rect_filled(
                Rect::from_center_size(close_rect.center(), Vec2::new(24.0, 24.0)),
                3.0,
                colors.row_hover_bg,
            );
        }
        painter.text(
            close_rect.center(),
            egui::Align2::CENTER_CENTER,
            "×",
            FontId::new(15.0, FontFamily::Monospace),
            if close_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        if close_resp.clicked() {
            self.settings_open = false;
            self.listening_shortcut = None;
            self.shortcut_notice = None;
            ctx.request_repaint();
            return;
        }

        let body_rect = Rect::from_min_max(
            Pos2::new(modal_rect.min.x + 14.0, header_rect.max.y + 12.0),
            Pos2::new(modal_rect.max.x - 14.0, modal_rect.max.y - 12.0),
        );

        match self.settings_section {
            SettingsSection::Theme => {
                let mut selected_theme: Option<ThemeId> = None;
                let row_h = 42.0;
                let row_gap = 8.0;
                let mut y = body_rect.min.y;

                for &theme in ThemeId::all() {
                    let is_active = self.config.theme_id == theme;
                    let item_rect =
                        Rect::from_min_size(Pos2::new(body_rect.min.x, y), Vec2::new(body_rect.width(), row_h));
                    let item_resp = ui.interact(
                        item_rect,
                        ui.make_persistent_id(("settings_theme_item", theme.as_str())),
                        Sense::click(),
                    );
                    if item_resp.hovered() {
                        ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                    }

                    let item_bg = if is_active {
                        colors.tab_active_bg
                    } else if item_resp.hovered() {
                        colors.row_hover_bg
                    } else {
                        colors.terminal_bg
                    };
                    let item_border = if is_active {
                        colors.accent
                    } else {
                        colors.border
                    };

                    painter.rect_filled(item_rect, 3.0, item_bg);
                    painter.rect_stroke(
                        item_rect,
                        3.0,
                        Stroke::new(1.0_f32, item_border),
                        egui::StrokeKind::Inside,
                    );

                    // Minimalist color swatches for the theme palette
                    let p = theme.palette();
                    let swatch_colors = [
                        p.terminal_bg_rgb(),
                        p.accent_color_rgb(),
                        p.text_main_rgb(),
                    ];
                    for (s_idx, rgb) in swatch_colors.iter().enumerate() {
                        let sw_center = Pos2::new(
                            item_rect.min.x + 18.0 + (s_idx as f32) * 14.0,
                            item_rect.center().y,
                        );
                        painter.circle_filled(
                            sw_center,
                            4.5,
                            Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                        );
                        painter.circle_stroke(
                            sw_center,
                            4.5,
                            Stroke::new(1.0_f32, colors.border),
                        );
                    }

                    painter.text(
                        Pos2::new(item_rect.min.x + 66.0, item_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        theme.display_name(),
                        FontId::new(12.5, FontFamily::Monospace),
                        if is_active {
                            colors.header_text
                        } else {
                            colors.file_text
                        },
                    );

                    if is_active {
                        painter.text(
                            Pos2::new(item_rect.max.x - 14.0, item_rect.center().y),
                            egui::Align2::RIGHT_CENTER,
                            "Activo",
                            FontId::new(11.0, FontFamily::Monospace),
                            colors.accent,
                        );
                    }

                    if item_resp.clicked() && !is_active {
                        selected_theme = Some(theme);
                    }

                    y += row_h + row_gap;
                }

                if let Some(new_theme) = selected_theme {
                    self.change_theme(ctx, new_theme);
                }
            }
            SettingsSection::Shortcuts => {
                let footer_h = 34.0;
                let list_rect = Rect::from_min_max(
                    body_rect.min,
                    Pos2::new(body_rect.max.x, (body_rect.max.y - footer_h - 6.0).max(body_rect.min.y + 40.0)),
                );
                let footer_rect = Rect::from_min_max(
                    Pos2::new(body_rect.min.x, body_rect.max.y - footer_h),
                    body_rect.max,
                );

                let mut toggle_listen: Option<ShortcutAction> = None;

                let mut list_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(list_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                list_ui.spacing_mut().item_spacing = Vec2::new(0.0, 4.0);

                egui::ScrollArea::vertical()
                    .id_salt("settings_shortcuts_scroll")
                    .auto_shrink([false, false])
                    .show(&mut list_ui, |scroll_ui| {
                        let row_w = scroll_ui.available_width().max(200.0);
                        let row_h = 28.0;
                        let label_font = FontId::new(11.5, FontFamily::Monospace);
                        let key_font = FontId::new(11.0, FontFamily::Monospace);

                        for &action in ShortcutAction::all() {
                            let is_listening = self.listening_shortcut == Some(action);
                            let (row_rect, _) = scroll_ui
                                .allocate_exact_size(Vec2::new(row_w, row_h), Sense::hover());

                            let btn_w = 152.0;
                            let btn_rect = Rect::from_min_size(
                                Pos2::new(row_rect.max.x - btn_w, row_rect.min.y + 2.0),
                                Vec2::new(btn_w, row_h - 4.0),
                            );
                            let btn_resp = scroll_ui.interact(
                                btn_rect,
                                scroll_ui.make_persistent_id(("shortcut_bind_btn", action.label())),
                                Sense::click(),
                            );
                            if btn_resp.hovered() {
                                scroll_ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                            }
                            if btn_resp.clicked() {
                                toggle_listen = Some(action);
                            }

                            if scroll_ui.is_rect_visible(row_rect) {
                                let r_painter = scroll_ui.painter_at(row_rect);
                                r_painter.text(
                                    Pos2::new(row_rect.min.x + 4.0, row_rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    action.label(),
                                    label_font.clone(),
                                    colors.file_text,
                                );

                                let btn_bg = if is_listening {
                                    colors.tab_active_bg
                                } else if btn_resp.hovered() {
                                    colors.row_hover_bg
                                } else {
                                    colors.terminal_bg
                                };
                                let btn_border = if is_listening {
                                    colors.accent
                                } else {
                                    colors.border
                                };
                                r_painter.rect_filled(btn_rect, 3.0, btn_bg);
                                r_painter.rect_stroke(
                                    btn_rect,
                                    3.0,
                                    Stroke::new(1.0_f32, btn_border),
                                    egui::StrokeKind::Inside,
                                );

                                let kb_text = if is_listening {
                                    String::from("Presiona teclas...")
                                } else {
                                    self.config.keybindings.get(action).display_label()
                                };
                                r_painter.text(
                                    btn_rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    kb_text,
                                    key_font.clone(),
                                    if is_listening {
                                        colors.accent
                                    } else {
                                        colors.header_text
                                    },
                                );
                            }
                        }
                    });

                if let Some(act) = toggle_listen {
                    if self.listening_shortcut == Some(act) {
                        self.listening_shortcut = None;
                    } else {
                        self.listening_shortcut = Some(act);
                    }
                    self.shortcut_notice = None;
                    ctx.request_repaint();
                }

                // Footer: notice message on the left, "Restaurar por defecto" button on the right
                let reset_w = 156.0;
                let reset_rect = Rect::from_min_size(
                    Pos2::new(footer_rect.max.x - reset_w, footer_rect.min.y + 4.0),
                    Vec2::new(reset_w, footer_h - 6.0),
                );
                let reset_resp = ui.interact(
                    reset_rect,
                    ui.make_persistent_id("settings_reset_shortcuts_btn"),
                    Sense::click(),
                );
                if reset_resp.hovered() {
                    ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
                }
                painter.rect_filled(
                    reset_rect,
                    3.0,
                    if reset_resp.hovered() {
                        colors.row_hover_bg
                    } else {
                        colors.terminal_bg
                    },
                );
                painter.rect_stroke(
                    reset_rect,
                    3.0,
                    Stroke::new(1.0_f32, colors.border),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    reset_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Restaurar por defecto",
                    FontId::new(11.0, FontFamily::Monospace),
                    if reset_resp.hovered() {
                        colors.header_text
                    } else {
                        colors.muted_text
                    },
                );

                if let Some(ref notice) = self.shortcut_notice {
                    let notice_font = FontId::new(10.5, FontFamily::Monospace);
                    let max_notice_w = (reset_rect.min.x - footer_rect.min.x - 8.0).max(20.0);
                    let truncated =
                        Self::truncate_with_ellipsis(ui, notice, &notice_font, max_notice_w);
                    painter.text(
                        Pos2::new(footer_rect.min.x + 2.0, reset_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        truncated,
                        notice_font,
                        colors.git_modified,
                    );
                }

                if reset_resp.clicked() {
                    self.listening_shortcut = None;
                    self.shortcut_notice = None;
                    if let Err(err) = self.config.reset_keybindings_to_default() {
                        self.last_error = Some(err.to_string());
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn render_about_modal(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        full_rect: Rect,
        colors: &UiColors,
    ) {
        let backdrop_color = Color32::from_rgba_unmultiplied(0, 0, 0, 145);
        ui.painter().rect_filled(full_rect, 0.0, backdrop_color);

        let modal_w = 436.0_f32.min((full_rect.width() - 40.0).max(300.0));
        let modal_h = 240.0_f32.min((full_rect.height() - 40.0).max(200.0));
        let modal_rect = Rect::from_center_size(full_rect.center(), Vec2::new(modal_w, modal_h));

        let backdrop_resp = ui.interact(
            full_rect,
            ui.make_persistent_id("about_modal_backdrop"),
            Sense::click_and_drag(),
        );
        if backdrop_resp.clicked() {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !modal_rect.contains(pos) {
                    self.about_open = false;
                    ctx.request_repaint();
                    return;
                }
            }
        }

        let painter = ui.painter_at(modal_rect);
        painter.rect_filled(modal_rect, 6.0, colors.sidebar_bg);
        painter.rect_stroke(
            modal_rect,
            6.0,
            Stroke::new(1.0_f32, colors.border),
            egui::StrokeKind::Inside,
        );

        let header_h = 38.0;
        let header_rect = Rect::from_min_size(modal_rect.min, Vec2::new(modal_w, header_h));
        painter.line_segment(
            [
                Pos2::new(header_rect.min.x, header_rect.max.y),
                Pos2::new(header_rect.max.x, header_rect.max.y),
            ],
            Stroke::new(1.0_f32, colors.border),
        );

        painter.text(
            Pos2::new(header_rect.min.x + 16.0, header_rect.center().y),
            egui::Align2::LEFT_CENTER,
            "About Sack Terminal",
            FontId::new(12.0, FontFamily::Monospace),
            colors.header_text,
        );

        let close_rect = Rect::from_min_size(
            Pos2::new(header_rect.max.x - 36.0, header_rect.min.y),
            Vec2::new(36.0, header_h),
        );
        let close_resp = ui.interact(
            close_rect,
            ui.make_persistent_id("about_modal_close_btn"),
            Sense::click(),
        );
        if close_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
            painter.rect_filled(
                Rect::from_center_size(close_rect.center(), Vec2::new(24.0, 24.0)),
                3.0,
                colors.row_hover_bg,
            );
        }
        painter.text(
            close_rect.center(),
            egui::Align2::CENTER_CENTER,
            "×",
            FontId::new(15.0, FontFamily::Monospace),
            if close_resp.hovered() {
                colors.header_text
            } else {
                colors.muted_text
            },
        );
        if close_resp.clicked() {
            self.about_open = false;
            ctx.request_repaint();
            return;
        }

        let left_x = modal_rect.min.x + 18.0;
        let right_x = modal_rect.max.x - 18.0;
        let mut y = header_rect.max.y + 18.0;

        let title_font = FontId::new(14.5, FontFamily::Monospace);
        let title_w = ui.fonts(|f| {
            f.layout_no_wrap("Sack Terminal".to_string(), title_font.clone(), colors.header_text)
                .size()
                .x
        });
        painter.text(
            Pos2::new(left_x, y),
            egui::Align2::LEFT_TOP,
            "Sack Terminal",
            title_font,
            colors.header_text,
        );

        let version_badge = concat!("v", env!("CARGO_PKG_VERSION"));
        let badge_font = FontId::new(10.5, FontFamily::Monospace);
        let badge_text_w = ui.fonts(|f| {
            f.layout_no_wrap(version_badge.to_string(), badge_font.clone(), colors.muted_text)
                .size()
                .x
        });
        let badge_rect = Rect::from_min_size(
            Pos2::new(left_x + title_w + 10.0, y + 1.0),
            Vec2::new(badge_text_w + 12.0, 18.0),
        );
        painter.rect_filled(badge_rect, 4.0, colors.terminal_bg);
        painter.rect_stroke(
            badge_rect,
            4.0,
            Stroke::new(1.0_f32, colors.border),
            egui::StrokeKind::Inside,
        );
        painter.text(
            badge_rect.center(),
            egui::Align2::CENTER_CENTER,
            version_badge,
            badge_font,
            colors.muted_text,
        );

        y += 28.0;
        let desc_font = FontId::new(11.5, FontFamily::Monospace);
        painter.text(
            Pos2::new(left_x, y),
            egui::Align2::LEFT_TOP,
            "Native cross-platform terminal emulator in Rust.",
            desc_font.clone(),
            colors.file_text,
        );
        y += 17.0;
        painter.text(
            Pos2::new(left_x, y),
            egui::Align2::LEFT_TOP,
            "Minimal GPU-rendered workspace with integrated Git explorer.",
            desc_font,
            colors.muted_text,
        );

        y += 26.0;
        painter.line_segment(
            [Pos2::new(left_x, y), Pos2::new(right_x, y)],
            Stroke::new(1.0_f32, colors.border),
        );

        y += 14.0;
        let key_font = FontId::new(11.0, FontFamily::Monospace);
        let val_font = FontId::new(11.0, FontFamily::Monospace);
        let row_step = 24.0;

        let static_rows = [
            ("Version", env!("CARGO_PKG_VERSION")),
            ("License", env!("CARGO_PKG_LICENSE")),
        ];
        for (label, value) in static_rows {
            let row_mid_y = y + 9.0;
            painter.text(
                Pos2::new(left_x, row_mid_y),
                egui::Align2::LEFT_CENTER,
                label,
                key_font.clone(),
                colors.muted_text,
            );
            painter.text(
                Pos2::new(right_x, row_mid_y),
                egui::Align2::RIGHT_CENTER,
                value,
                val_font.clone(),
                colors.header_text,
            );
            y += row_step;
        }

        let repo_mid_y = y + 9.0;
        painter.text(
            Pos2::new(left_x, repo_mid_y),
            egui::Align2::LEFT_CENTER,
            "Repository",
            key_font,
            colors.muted_text,
        );

        let repo_size = ui.fonts(|f| {
            f.layout_no_wrap(REPO_DISPLAY.to_string(), val_font.clone(), colors.accent)
                .size()
        });
        let repo_rect = Rect::from_min_size(
            Pos2::new(right_x - repo_size.x, repo_mid_y - repo_size.y * 0.5),
            repo_size,
        );
        let repo_resp = ui.interact(
            repo_rect.expand2(Vec2::new(2.0, 3.0)),
            ui.make_persistent_id("about_modal_repo_link"),
            Sense::click(),
        );
        if repo_resp.hovered() {
            ui.output_mut(|o| o.cursor_icon = CursorIcon::PointingHand);
            painter.line_segment(
                [
                    Pos2::new(repo_rect.min.x, repo_rect.max.y + 1.0),
                    Pos2::new(repo_rect.max.x, repo_rect.max.y + 1.0),
                ],
                Stroke::new(1.0_f32, colors.accent),
            );
        }
        painter.text(
            Pos2::new(right_x, repo_mid_y),
            egui::Align2::RIGHT_CENTER,
            REPO_DISPLAY,
            val_font,
            colors.accent,
        );
        if repo_resp.clicked() {
            ctx.open_url(egui::OpenUrl::new_tab(REPO_URL));
        }
    }
}

impl eframe::App for SackTerminalApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        if let Some(ref rx) = self.initial_load_rx {
            if let Ok((git_info, tree_nodes, watcher)) = rx.try_recv() {
                Self::seed_default_expanded(&tree_nodes, &mut self.expanded_dirs);
                self.git_info = git_info;
                self.tree_nodes = tree_nodes;
                self.watcher = watcher;
                self.initial_load_rx = None;
            }
        }

        if let Some(ref watcher) = self.watcher {
            if watcher.try_recv_change() {
                self.refresh_workspace();
            }
        }

        let colors = self.cached_colors;

        self.handle_keyboard_input(ctx);

        let central_frame = egui::Frame {
            fill: colors.terminal_bg,
            inner_margin: Margin::same(0),
            outer_margin: Margin::same(0),
            stroke: Stroke::NONE,
            ..Default::default()
        };

        let mut menu_bounds = Rect::NOTHING;

        egui::CentralPanel::default()
            .frame(central_frame)
            .show(ctx, |ui| {
                let outer_rect = ui.max_rect();
                let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                let full_rect = if is_maximized {
                    outer_rect
                } else {
                    outer_rect.shrink(1.0)
                };
                menu_bounds = full_rect;

                let sidebar_width = if self.sidebar_open {
                    AppConfig::clamp_sidebar_width(self.config.sidebar_width)
                        .min((full_rect.width() - 120.0).max(MIN_SIDEBAR_WIDTH))
                } else {
                    0.0
                };

                let titlebar_rect = Rect::from_min_size(
                    full_rect.min,
                    Vec2::new(full_rect.width(), TITLEBAR_HEIGHT),
                );
                let body_top = full_rect.min.y + TITLEBAR_HEIGHT;

                let canvas_rect = Rect::from_min_max(
                    Pos2::new(full_rect.min.x + sidebar_width, body_top),
                    full_rect.max,
                );

                self.render_title_bar(ui, ctx, titlebar_rect, sidebar_width, &colors);
                self.render_terminal_canvas(ui, ctx, canvas_rect, &colors);
                if self.sidebar_open {
                    let sidebar_rect = Rect::from_min_max(
                        Pos2::new(full_rect.min.x, body_top),
                        Pos2::new(full_rect.min.x + sidebar_width, full_rect.max.y),
                    );
                    self.render_sidebar(ui, ctx, sidebar_rect, &colors);
                }

                if self.settings_open {
                    let latest_colors = self.cached_colors;
                    self.render_settings_modal(ui, ctx, full_rect, &latest_colors);
                } else if self.about_open {
                    let latest_colors = self.cached_colors;
                    self.render_about_modal(ui, ctx, full_rect, &latest_colors);
                }

                if !is_maximized {
                    ui.painter().rect_stroke(
                        outer_rect,
                        0.0,
                        Stroke::new(1.0_f32, colors.border),
                        egui::StrokeKind::Inside,
                    );
                    Self::handle_window_resize_borders(ctx, outer_rect);
                }
            });

        if self.tab_context_menu.is_some() {
            let latest_colors = self.cached_colors;
            self.render_tab_context_menu(ctx, menu_bounds, &latest_colors);
        }
        if self.pane_context_menu.is_some() {
            let latest_colors = self.cached_colors;
            self.render_pane_context_menu(ctx, menu_bounds, &latest_colors);
        }
        if self.titlebar_menu.is_some() {
            let latest_colors = self.cached_colors;
            self.render_titlebar_menu(ctx, menu_bounds, &latest_colors);
        }
    }
}

fn main() -> Result<()> {
    let config = AppConfig::load_or_default();

    let renderer = match config.renderer {
        RendererBackend::Glow => eframe::Renderer::Glow,
        RendererBackend::Wgpu => eframe::Renderer::Wgpu,
    };

    let wgpu_options = eframe::egui_wgpu::WgpuConfiguration {
        present_mode: eframe::wgpu::PresentMode::AutoNoVsync,
        desired_maximum_frame_latency: Some(1),
        ..Default::default()
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("sack-terminal")
            .with_title("Sack Terminal")
            .with_decorations(false)
            .with_transparent(false)
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([640.0, 400.0]),
        renderer,
        vsync: false,
        wgpu_options,
        ..Default::default()
    };

    eframe::run_native(
        "Sack Terminal",
        native_options,
        Box::new(move |cc| Ok(Box::new(SackTerminalApp::new(cc, config)?))),
    )
    .map_err(|e| anyhow!("Application runtime failure: {e}"))?;

    Ok(())
}
