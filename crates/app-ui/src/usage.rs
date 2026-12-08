use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Color32, FontFamily, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use term_core::{Cell, TerminalGrid};

use crate::{PaneId, UiColors};

const BURN_RATE_WINDOW: Duration = Duration::from_secs(15 * 60);
const SAMPLE_PUSH_INTERVAL: Duration = Duration::from_secs(5);
const GRID_SCAN_INTERVAL: Duration = Duration::from_secs(1);
const ITER_IDLE_TIMEOUT: Duration = Duration::from_secs(3);
const CHARS_PER_TOKEN: u64 = 4;
const MAX_QUOTA_HISTORY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaWindowKind {
    FiveHour,
    Weekly,
}

impl QuotaWindowKind {
    fn label(self) -> &'static str {
        match self {
            Self::FiveHour => "FIVE HOUR LIMIT",
            Self::Weekly => "WEEKLY LIMIT",
        }
    }

    fn window_hours(self) -> f64 {
        match self {
            Self::FiveHour => 5.0,
            Self::Weekly => 168.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub captured_at: Instant,
    pub remaining_pct: f64,
    pub refresh_in: Option<Duration>,
    pub refresh_label: String,
}

#[derive(Debug, Clone)]
pub struct QuotaWindowState {
    pub kind: QuotaWindowKind,
    pub latest: QuotaSnapshot,
    pub history: VecDeque<QuotaSnapshot>,
}

impl QuotaWindowState {
    fn new(kind: QuotaWindowKind, snap: QuotaSnapshot) -> Self {
        let mut history = VecDeque::with_capacity(8);
        history.push_back(snap.clone());
        Self {
            kind,
            latest: snap,
            history,
        }
    }

    fn record_snapshot(&mut self, snap: QuotaSnapshot) {
        let should_push = self
            .history
            .back()
            .map(|prev| {
                let pct_changed = (prev.remaining_pct - snap.remaining_pct).abs() >= 0.005;
                let elapsed_enough = snap.captured_at.duration_since(prev.captured_at)
                    >= Duration::from_secs(60);
                pct_changed || elapsed_enough
            })
            .unwrap_or(true);

        // If quota jumped up significantly (window reset), start fresh history
        if let Some(prev) = self.history.back() {
            if snap.remaining_pct > prev.remaining_pct + 2.0 {
                self.history.clear();
            }
        }

        if should_push {
            self.history.push_back(snap.clone());
            while self.history.len() > MAX_QUOTA_HISTORY {
                self.history.pop_front();
            }
        }
        self.latest = snap;
    }

    pub fn effective_refresh_in(&self, now: Instant) -> Option<Duration> {
        let base = self.latest.refresh_in?;
        let elapsed = now.duration_since(self.latest.captured_at);
        Some(base.saturating_sub(elapsed))
    }

    /// Returns `(pct_per_hour, is_from_snapshots)`.
    pub fn burn_rate_pct_per_hour(&self, now: Instant) -> (f64, bool) {
        let max_age_secs = self.kind.window_hours() * 3600.0;
        let latest = &self.latest;

        for prev in &self.history {
            let elapsed_secs = latest
                .captured_at
                .duration_since(prev.captured_at)
                .as_secs_f64();
            if elapsed_secs >= 10.0
                && elapsed_secs <= max_age_secs
                && prev.remaining_pct > latest.remaining_pct + 0.001
            {
                let delta_pct = prev.remaining_pct - latest.remaining_pct;
                return (delta_pct / (elapsed_secs / 3600.0), true);
            }
        }

        // Initial estimate from a single snapshot using elapsed time in the current window
        if latest.remaining_pct < 99.995 {
            if let Some(rem_dur) = self.effective_refresh_in(now) {
                let window_h = self.kind.window_hours();
                let rem_h = rem_dur.as_secs_f64() / 3600.0;
                if rem_h < window_h {
                    let elapsed_h = (window_h - rem_h).max(0.05);
                    let consumed_pct = (100.0 - latest.remaining_pct).max(0.0);
                    return (consumed_pct / elapsed_h, false);
                }
            }
        }

        (0.0, false)
    }

    /// Returns `(projection_text, reaches_reset, is_warning)`.
    pub fn projection_summary(&self, now: Instant) -> (String, bool, bool) {
        if self.latest.remaining_pct <= 0.01 {
            return (String::from("0m · cuota agotada"), false, true);
        }

        let (rate_per_hour, _) = self.burn_rate_pct_per_hour(now);
        if rate_per_hour <= 0.001 {
            return (String::from("— · sin consumo detectado"), true, false);
        }

        let hours_to_zero = self.latest.remaining_pct / rate_per_hour;
        let dur_str = format_hours_duration(hours_to_zero);

        if let Some(rem_dur) = self.effective_refresh_in(now) {
            let rem_hours = rem_dur.as_secs_f64() / 3600.0;
            if hours_to_zero >= rem_hours {
                (format!("{dur_str} · llega al reset"), true, false)
            } else {
                (
                    format!("{dur_str} · se agota antes del reset"),
                    false,
                    true,
                )
            }
        } else {
            (format!("{dur_str} hasta 0%"), true, false)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelGroupQuota {
    pub name: String,
    pub five_hour: Option<QuotaWindowState>,
    pub weekly: Option<QuotaWindowState>,
}

#[derive(Debug, Clone, Copy)]
struct UsageSample {
    at: Instant,
    tokens: u64,
}

struct PaneUsageState {
    estimated_chars: u64,
    last_grid_scan: Instant,
    last_scrollback_len: usize,
    last_row_hashes: Vec<u64>,
    samples: VecDeque<UsageSample>,
    last_sample_push: Instant,
    current_iter_chars: u64,
    last_iter_chars: u64,
    iter_active: bool,
    last_output_at: Instant,
}

impl PaneUsageState {
    fn new(now: Instant) -> Self {
        let mut samples = VecDeque::new();
        samples.push_back(UsageSample { at: now, tokens: 0 });
        Self {
            estimated_chars: 0,
            last_grid_scan: now.checked_sub(GRID_SCAN_INTERVAL).unwrap_or(now),
            last_scrollback_len: 0,
            last_row_hashes: Vec::new(),
            samples,
            last_sample_push: now,
            current_iter_chars: 0,
            last_iter_chars: 0,
            iter_active: false,
            last_output_at: now,
        }
    }

    fn tokens(&self) -> u64 {
        self.estimated_chars / CHARS_PER_TOKEN
    }

    fn last_iter_tokens(&self) -> u64 {
        let chars = if self.iter_active && self.current_iter_chars > 0 {
            self.current_iter_chars
        } else {
            self.last_iter_chars
        };
        chars / CHARS_PER_TOKEN
    }

    fn start_iteration(&mut self, now: Instant) {
        if self.iter_active && self.current_iter_chars > 0 {
            self.last_iter_chars = self.current_iter_chars;
        }
        self.current_iter_chars = 0;
        self.iter_active = true;
        self.last_output_at = now;
    }

    fn check_iteration_idle(&mut self, now: Instant) {
        if self.iter_active && now.duration_since(self.last_output_at) >= ITER_IDLE_TIMEOUT {
            if self.current_iter_chars > 0 {
                self.last_iter_chars = self.current_iter_chars;
            }
            self.iter_active = false;
        }
    }

    fn push_sample_if_due(&mut self, now: Instant) {
        if now.duration_since(self.last_sample_push) >= SAMPLE_PUSH_INTERVAL {
            self.last_sample_push = now;
            self.samples.push_back(UsageSample {
                at: now,
                tokens: self.tokens(),
            });
            prune_samples(&mut self.samples, now);
        }
    }
}

pub struct UsageTracker {
    started_at: Instant,
    panes: HashMap<PaneId, PaneUsageState>,
    quota_groups: Vec<ModelGroupQuota>,
    last_quota_capture: Option<Instant>,
    pub status_notice: Option<(String, Instant)>,
}

impl UsageTracker {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            panes: HashMap::new(),
            quota_groups: Vec::new(),
            last_quota_capture: None,
            status_notice: None,
        }
    }

    pub fn set_notice(&mut self, msg: String) {
        self.status_notice = Some((msg, Instant::now()));
    }

    pub fn record_input_bytes(&mut self, pane_id: PaneId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let now = Instant::now();
        let state = self
            .panes
            .entry(pane_id)
            .or_insert_with(|| PaneUsageState::new(now));
        state.estimated_chars = state.estimated_chars.saturating_add(bytes.len() as u64);
        if bytes.contains(&b'\r') || bytes.contains(&b'\n') {
            state.start_iteration(now);
        }
        state.push_sample_if_due(now);
    }

    pub fn record_pasted_text(&mut self, pane_id: PaneId, text: &str) {
        if text.is_empty() {
            return;
        }
        let now = Instant::now();
        let state = self
            .panes
            .entry(pane_id)
            .or_insert_with(|| PaneUsageState::new(now));
        let count = text.chars().count() as u64;
        state.estimated_chars = state.estimated_chars.saturating_add(count);
        if text.contains('\r') || text.contains('\n') {
            state.start_iteration(now);
        }
        state.push_sample_if_due(now);
    }

    pub fn sample_pane_grid(
        &mut self,
        pane_id: PaneId,
        grid: &Arc<Mutex<TerminalGrid>>,
        dirty: bool,
        now: Instant,
    ) {
        let mut parsed_usage: Vec<ParsedGroup> = Vec::new();

        {
            let state = self
                .panes
                .entry(pane_id)
                .or_insert_with(|| PaneUsageState::new(now));

            if dirty && now.duration_since(state.last_grid_scan) >= GRID_SCAN_INTERVAL {
                state.last_grid_scan = now;
                if let Ok(guard) = grid.lock() {
                    let mut delta_chars: u64 = 0;

                    let scrollback = guard.scrollback_rows();
                    let sb_len = scrollback.len();
                    if sb_len > state.last_scrollback_len {
                        for row_idx in state.last_scrollback_len..sb_len {
                            if let Some(row) = scrollback.get(row_idx) {
                                delta_chars = delta_chars.saturating_add(count_row_chars(row));
                            }
                        }
                    }
                    state.last_scrollback_len = sb_len;

                    let screen = guard.screen_rows();
                    if state.last_row_hashes.len() != screen.len() {
                        state.last_row_hashes.resize(screen.len(), 0);
                    }

                    for (idx, row) in screen.iter().enumerate() {
                        let (hash, chars) = hash_and_count_row(row);
                        if let Some(prev_hash) = state.last_row_hashes.get_mut(idx) {
                            if *prev_hash != hash {
                                *prev_hash = hash;
                                delta_chars = delta_chars.saturating_add(chars);
                            }
                        }
                    }

                    if delta_chars > 0 {
                        state.estimated_chars = state.estimated_chars.saturating_add(delta_chars);
                        state.last_output_at = now;
                        if state.iter_active {
                            state.current_iter_chars =
                                state.current_iter_chars.saturating_add(delta_chars);
                            state.last_iter_chars = state.current_iter_chars;
                        }
                    }

                    parsed_usage = parse_agy_usage_from_grid(&guard);
                }
            }

            state.check_iteration_idle(now);
            state.push_sample_if_due(now);
        }

        if !parsed_usage.is_empty() {
            self.merge_parsed_quota(parsed_usage, now);
        }
    }

    pub fn on_pane_closed(&mut self, pane_id: PaneId) {
        self.panes.remove(&pane_id);
    }

    pub fn tick(&mut self, now: Instant) {
        if let Some((_, at)) = &self.status_notice {
            if now.duration_since(*at) >= Duration::from_secs(6) {
                self.status_notice = None;
            }
        }
    }

    pub fn reset_session(&mut self) {
        let now = Instant::now();
        self.started_at = now;
        for state in self.panes.values_mut() {
            state.estimated_chars = 0;
            state.current_iter_chars = 0;
            state.last_iter_chars = 0;
            state.iter_active = false;
            state.samples.clear();
            state.samples.push_back(UsageSample { at: now, tokens: 0 });
            state.last_sample_push = now;
        }
    }

    pub fn pane_tokens(&self, pane_id: PaneId) -> u64 {
        self.panes.get(&pane_id).map(|p| p.tokens()).unwrap_or(0)
    }

    pub fn pane_last_iter_tokens(&self, pane_id: PaneId) -> (u64, bool) {
        self.panes
            .get(&pane_id)
            .map(|p| (p.last_iter_tokens(), p.iter_active))
            .unwrap_or((0, false))
    }

    pub fn pane_burn_rate(&self, pane_id: PaneId, now: Instant) -> f64 {
        let Some(state) = self.panes.get(&pane_id) else {
            return 0.0;
        };
        calc_token_burn_rate(&state.samples, state.tokens(), self.started_at, now)
    }

    pub fn quota_groups(&self) -> &[ModelGroupQuota] {
        &self.quota_groups
    }

    pub fn last_quota_capture(&self) -> Option<Instant> {
        self.last_quota_capture
    }

    fn merge_parsed_quota(&mut self, groups: Vec<ParsedGroup>, now: Instant) {
        let mut any_updated = false;
        for parsed in groups {
            let group_pos = self
                .quota_groups
                .iter()
                .position(|g| g.name.eq_ignore_ascii_case(&parsed.name));

            let target = if let Some(idx) = group_pos {
                self.quota_groups.get_mut(idx)
            } else {
                self.quota_groups.push(ModelGroupQuota {
                    name: parsed.name,
                    five_hour: None,
                    weekly: None,
                });
                self.quota_groups.last_mut()
            };

            if let Some(group) = target {
                if let Some(fh) = parsed.five_hour {
                    let snap = QuotaSnapshot {
                        captured_at: now,
                        remaining_pct: fh.remaining_pct,
                        refresh_in: fh.refresh_in,
                        refresh_label: fh.refresh_label,
                    };
                    match &mut group.five_hour {
                        Some(existing) => existing.record_snapshot(snap),
                        None => group.five_hour = Some(QuotaWindowState::new(QuotaWindowKind::FiveHour, snap)),
                    }
                    any_updated = true;
                }
                if let Some(wk) = parsed.weekly {
                    let snap = QuotaSnapshot {
                        captured_at: now,
                        remaining_pct: wk.remaining_pct,
                        refresh_in: wk.refresh_in,
                        refresh_label: wk.refresh_label,
                    };
                    match &mut group.weekly {
                        Some(existing) => existing.record_snapshot(snap),
                        None => group.weekly = Some(QuotaWindowState::new(QuotaWindowKind::Weekly, snap)),
                    }
                    any_updated = true;
                }
            }
        }

        if any_updated {
            self.last_quota_capture = Some(now);
        }
    }
}

pub struct SessionUsageRow {
    pub tab_index: usize,
    pub pane_id: PaneId,
    pub label: String,
    pub is_agent: bool,
    pub is_alive: bool,
    pub last_iter_tokens: u64,
    pub iter_active: bool,
    pub total_tokens: u64,
    pub burn_rate_per_min: f64,
}

pub enum UsageUiAction {
    None,
    RefreshAgyUsage,
    ResetSession,
    FocusSession { tab_index: usize, pane_id: PaneId },
}

pub fn render_usage_tab(
    ui: &mut egui::Ui,
    canvas_rect: Rect,
    colors: &UiColors,
    tracker: &UsageTracker,
    rows: &[SessionUsageRow],
    has_active_agy: bool,
) -> UsageUiAction {
    let mut action = UsageUiAction::None;
    let now = Instant::now();

    let painter = ui.painter_at(canvas_rect);
    painter.rect_filled(canvas_rect, 0.0, colors.terminal_bg);

    let content_rect = canvas_rect.shrink2(Vec2::new(24.0, 18.0));
    if content_rect.width() <= 60.0 || content_rect.height() <= 60.0 {
        return UsageUiAction::None;
    }

    let mut child_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect)
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    child_ui.set_clip_rect(content_rect.intersect(ui.clip_rect()));

    let title_font = FontId::new(13.5, FontFamily::Monospace);
    let label_font = FontId::new(10.5, FontFamily::Monospace);
    let big_pct_font = FontId::new(18.0, FontFamily::Monospace);
    let body_font = FontId::new(12.0, FontFamily::Monospace);
    let small_font = FontId::new(11.0, FontFamily::Monospace);

    let w = content_rect.width();

    // 1. Top header row
    let top_row_h = 34.0;
    let (top_rect, _) = child_ui.allocate_exact_size(Vec2::new(w, top_row_h), Sense::hover());
    let top_painter = child_ui.painter_at(top_rect);

    top_painter.text(
        Pos2::new(top_rect.min.x, top_rect.min.y + 7.0),
        egui::Align2::LEFT_CENTER,
        "USAGE & PLAN QUOTA",
        title_font,
        colors.header_text,
    );

    let subtitle = if let Some((ref notice, _)) = tracker.status_notice {
        notice.clone()
    } else if let Some(last_cap) = tracker.last_quota_capture() {
        let secs = now.duration_since(last_cap).as_secs();
        format!(
            "Cuota capturada de /usage (PTY) · actualizada hace {}",
            format_age_secs(secs)
        )
    } else {
        String::from("Sin snapshot de /usage aún · ejecutá /usage en agy o pulsá \"Refrescar /usage\"")
    };
    top_painter.text(
        Pos2::new(top_rect.min.x, top_rect.min.y + 23.0),
        egui::Align2::LEFT_CENTER,
        subtitle,
        small_font.clone(),
        if tracker.status_notice.is_some() {
            colors.accent
        } else {
            colors.muted_text
        },
    );

    let reset_btn_w = 128.0;
    let refresh_btn_w = 136.0;
    let btn_h = 24.0;
    let btn_y = top_rect.center().y - btn_h * 0.5;

    let reset_rect = Rect::from_min_size(
        Pos2::new(top_rect.max.x - reset_btn_w, btn_y),
        Vec2::new(reset_btn_w, btn_h),
    );
    let refresh_rect = Rect::from_min_size(
        Pos2::new(reset_rect.min.x - 8.0 - refresh_btn_w, btn_y),
        Vec2::new(refresh_btn_w, btn_h),
    );

    if draw_flat_button(
        &mut child_ui,
        refresh_rect,
        "usage_refresh_agy_btn",
        "Refrescar /usage",
        &small_font,
        colors,
        has_active_agy,
    ) {
        action = UsageUiAction::RefreshAgyUsage;
    }

    if draw_flat_button(
        &mut child_ui,
        reset_rect,
        "usage_reset_session_btn",
        "Reiniciar sesión",
        &small_font,
        colors,
        false,
    ) {
        action = UsageUiAction::ResetSession;
    }

    child_ui.add_space(10.0);
    draw_h_divider(&mut child_ui, w, colors.border);
    child_ui.add_space(12.0);

    // Scrollable body containing both Plan Quota and Session/Iteration Table
    let scroll_h = (content_rect.max.y - child_ui.cursor().min.y - 22.0).max(80.0);
    egui::ScrollArea::vertical()
        .id_salt("usage_main_scroll")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(&mut child_ui, |body_ui| {
            // 2. Plan Quota section (real percentages from /usage)
            let (q_sec_rect, _) =
                body_ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::hover());
            body_ui.painter_at(q_sec_rect).text(
                Pos2::new(q_sec_rect.min.x, q_sec_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "CUOTA DEL PLAN (PORCENTAJES /usage)",
                label_font.clone(),
                colors.muted_text,
            );
            body_ui.add_space(8.0);

            let groups = tracker.quota_groups();
            if groups.is_empty() {
                let (empty_q, _) =
                    body_ui.allocate_exact_size(Vec2::new(w, 42.0), Sense::hover());
                let ep = body_ui.painter_at(empty_q);
                ep.text(
                    Pos2::new(empty_q.min.x, empty_q.min.y + 12.0),
                    egui::Align2::LEFT_CENTER,
                    "No se detectó salida de /usage en ninguna pestaña.",
                    body_font.clone(),
                    colors.header_text,
                );
                ep.text(
                    Pos2::new(empty_q.min.x, empty_q.min.y + 30.0),
                    egui::Align2::LEFT_CENTER,
                    "Abrí agy y corré /usage (o hacé clic en \"Refrescar /usage\") para capturar Five Hour Limit y Weekly Limit.",
                    small_font.clone(),
                    colors.muted_text,
                );
            } else {
                for (g_idx, group) in groups.iter().enumerate() {
                    if g_idx > 0 {
                        body_ui.add_space(10.0);
                        draw_h_divider(body_ui, w, colors.border);
                        body_ui.add_space(10.0);
                    }

                    let (grp_hdr, _) =
                        body_ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::hover());
                    body_ui.painter_at(grp_hdr).text(
                        Pos2::new(grp_hdr.min.x, grp_hdr.center().y),
                        egui::Align2::LEFT_CENTER,
                        &group.name,
                        body_font.clone(),
                        colors.header_text,
                    );
                    body_ui.add_space(6.0);

                    let panel_h = 84.0;
                    let (row_rect, _) =
                        body_ui.allocate_exact_size(Vec2::new(w, panel_h), Sense::hover());
                    let rp = body_ui.painter_at(row_rect);
                    let half_w = row_rect.width() * 0.5;

                    let left_rect = Rect::from_min_max(
                        row_rect.min,
                        Pos2::new(row_rect.min.x + half_w - 12.0, row_rect.max.y),
                    );
                    let right_rect = Rect::from_min_max(
                        Pos2::new(row_rect.min.x + half_w + 14.0, row_rect.min.y),
                        row_rect.max,
                    );

                    rp.vline(
                        row_rect.min.x + half_w,
                        row_rect.min.y + 2.0..=row_rect.max.y - 2.0,
                        Stroke::new(1.0_f32, colors.border),
                    );

                    draw_quota_window_column(
                        &rp,
                        left_rect,
                        QuotaWindowKind::FiveHour,
                        group.five_hour.as_ref(),
                        now,
                        colors,
                        &label_font,
                        &big_pct_font,
                        &small_font,
                    );
                    draw_quota_window_column(
                        &rp,
                        right_rect,
                        QuotaWindowKind::Weekly,
                        group.weekly.as_ref(),
                        now,
                        colors,
                        &label_font,
                        &big_pct_font,
                        &small_font,
                    );
                }
            }

            body_ui.add_space(16.0);
            draw_h_divider(body_ui, w, colors.border);
            body_ui.add_space(14.0);

            // 3. Session & Iteration Token Table
            let total_session_tokens: u64 = rows
                .iter()
                .fold(0u64, |acc, r| acc.saturating_add(r.total_tokens));
            let active_agents = rows.iter().filter(|r| r.is_alive && r.is_agent).count();

            let (sec_rect, _) =
                body_ui.allocate_exact_size(Vec2::new(w, 18.0), Sense::hover());
            let sp = body_ui.painter_at(sec_rect);
            sp.text(
                Pos2::new(sec_rect.min.x, sec_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "CONSUMO POR SESIÓN E ITERACIÓN (TOKENS ESTIMADOS)",
                label_font.clone(),
                colors.muted_text,
            );
            sp.text(
                Pos2::new(sec_rect.max.x, sec_rect.center().y),
                egui::Align2::RIGHT_CENTER,
                format!(
                    "Total sesiones: {} tok · {} agentes activos",
                    format_tokens(total_session_tokens),
                    active_agents
                ),
                small_font.clone(),
                colors.muted_text,
            );

            body_ui.add_space(6.0);

            let c_session_x = 0.0;
            let c_status_x = (w * 0.32).max(140.0);
            let c_iter_x = (w * 0.54).max(240.0);
            let c_total_x = (w * 0.74).max(330.0);
            let c_rate_right = w;

            let (hdr_rect, _) =
                body_ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::hover());
            let hp = body_ui.painter_at(hdr_rect);
            hp.text(
                Pos2::new(hdr_rect.min.x + c_session_x, hdr_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "SESIÓN",
                label_font.clone(),
                colors.muted_text,
            );
            hp.text(
                Pos2::new(hdr_rect.min.x + c_status_x, hdr_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "ESTADO",
                label_font.clone(),
                colors.muted_text,
            );
            hp.text(
                Pos2::new(hdr_rect.min.x + c_iter_x, hdr_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "ÚLT. ITER.",
                label_font.clone(),
                colors.muted_text,
            );
            hp.text(
                Pos2::new(hdr_rect.min.x + c_total_x, hdr_rect.center().y),
                egui::Align2::LEFT_CENTER,
                "TOTAL SESIÓN",
                label_font.clone(),
                colors.muted_text,
            );
            hp.text(
                Pos2::new(hdr_rect.min.x + c_rate_right, hdr_rect.center().y),
                egui::Align2::RIGHT_CENTER,
                "RITMO",
                label_font.clone(),
                colors.muted_text,
            );
            hp.hline(
                hdr_rect.x_range(),
                hdr_rect.max.y,
                Stroke::new(1.0_f32, colors.border),
            );

            if rows.is_empty() {
                let (empty_r, _) =
                    body_ui.allocate_exact_size(Vec2::new(w, 34.0), Sense::hover());
                body_ui.painter_at(empty_r).text(
                    Pos2::new(empty_r.min.x, empty_r.center().y),
                    egui::Align2::LEFT_CENTER,
                    "No hay sesiones de terminal abiertas.",
                    body_font.clone(),
                    colors.muted_text,
                );
            } else {
                for row in rows {
                    let (row_rect, row_resp) =
                        body_ui.allocate_exact_size(Vec2::new(w, 30.0), Sense::click());
                    let rp = body_ui.painter_at(row_rect);

                    if row_resp.hovered() {
                        rp.rect_filled(row_rect, 0.0, colors.row_hover_bg);
                        body_ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
                    }
                    if row_resp.clicked() {
                        action = UsageUiAction::FocusSession {
                            tab_index: row.tab_index,
                            pane_id: row.pane_id,
                        };
                    }

                    let dot_color = if !row.is_alive {
                        colors.ignored_text
                    } else if row.is_agent {
                        colors.accent
                    } else {
                        colors.muted_text
                    };
                    rp.circle_filled(
                        Pos2::new(row_rect.min.x + 5.0, row_rect.center().y),
                        3.0,
                        dot_color,
                    );

                    rp.text(
                        Pos2::new(row_rect.min.x + c_session_x + 16.0, row_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        &row.label,
                        body_font.clone(),
                        if row.is_agent {
                            colors.accent
                        } else {
                            colors.header_text
                        },
                    );

                    let status_label = if !row.is_alive {
                        "cerrado"
                    } else if row.iter_active {
                        "iterando..."
                    } else if row.is_agent {
                        "agente activo"
                    } else {
                        "activo"
                    };
                    rp.text(
                        Pos2::new(row_rect.min.x + c_status_x, row_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        status_label,
                        small_font.clone(),
                        if row.iter_active || (row.is_agent && row.is_alive) {
                            colors.accent
                        } else {
                            colors.muted_text
                        },
                    );

                    let iter_text = if row.last_iter_tokens == 0 && !row.iter_active {
                        String::from("—")
                    } else if row.iter_active {
                        format!("{}…", format_tokens(row.last_iter_tokens))
                    } else {
                        format_tokens(row.last_iter_tokens)
                    };
                    rp.text(
                        Pos2::new(row_rect.min.x + c_iter_x, row_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        iter_text,
                        body_font.clone(),
                        if row.last_iter_tokens > 0 {
                            colors.header_text
                        } else {
                            colors.muted_text
                        },
                    );

                    rp.text(
                        Pos2::new(row_rect.min.x + c_total_x, row_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        format_tokens(row.total_tokens),
                        body_font.clone(),
                        colors.header_text,
                    );

                    rp.text(
                        Pos2::new(row_rect.min.x + c_rate_right, row_rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        format_rate(row.burn_rate_per_min),
                        body_font.clone(),
                        if row.burn_rate_per_min > 0.01 {
                            colors.header_text
                        } else {
                            colors.muted_text
                        },
                    );

                    rp.hline(
                        row_rect.x_range(),
                        row_rect.max.y,
                        Stroke::new(1.0_f32, colors.border),
                    );
                }
            }
        });

    child_ui.add_space(4.0);
    let (foot_r, _) = child_ui.allocate_exact_size(Vec2::new(w, 16.0), Sense::hover());
    child_ui.painter_at(foot_r).text(
        Pos2::new(foot_r.min.x, foot_r.center().y),
        egui::Align2::LEFT_CENTER,
        "Cuota: parser automático de /usage en PTY · Tokens sesión/iteración: estimación chars / 4 · Clic en fila para ir a la sesión",
        label_font,
        colors.ignored_text,
    );

    action
}

#[allow(clippy::too_many_arguments)]
fn draw_quota_window_column(
    painter: &egui::Painter,
    rect: Rect,
    kind: QuotaWindowKind,
    state: Option<&QuotaWindowState>,
    now: Instant,
    colors: &UiColors,
    label_font: &FontId,
    big_pct_font: &FontId,
    small_font: &FontId,
) {
    painter.text(
        Pos2::new(rect.min.x, rect.min.y + 8.0),
        egui::Align2::LEFT_CENTER,
        kind.label(),
        label_font.clone(),
        colors.muted_text,
    );

    let Some(win) = state else {
        painter.text(
            Pos2::new(rect.min.x, rect.min.y + 34.0),
            egui::Align2::LEFT_CENTER,
            "—",
            big_pct_font.clone(),
            colors.muted_text,
        );
        painter.text(
            Pos2::new(rect.min.x, rect.min.y + 60.0),
            egui::Align2::LEFT_CENTER,
            "Sin datos en este grupo",
            small_font.clone(),
            colors.ignored_text,
        );
        return;
    };

    let pct = win.latest.remaining_pct.clamp(0.0, 100.0);
    let pct_color = if pct <= 15.0 {
        colors.git_modified
    } else {
        colors.header_text
    };

    let refresh_text = if let Some(rem) = win.effective_refresh_in(now) {
        format!("Refreshes in {}", format_duration_short(rem))
    } else if !win.latest.refresh_label.is_empty() {
        format!("Refreshes in {}", win.latest.refresh_label)
    } else {
        String::new()
    };

    if !refresh_text.is_empty() {
        painter.text(
            Pos2::new(rect.max.x, rect.min.y + 8.0),
            egui::Align2::RIGHT_CENTER,
            refresh_text,
            small_font.clone(),
            colors.muted_text,
        );
    }

    painter.text(
        Pos2::new(rect.min.x, rect.min.y + 28.0),
        egui::Align2::LEFT_CENTER,
        format!("{pct:.2}%"),
        big_pct_font.clone(),
        pct_color,
    );

    // 3px flat progress hairline showing remaining %
    let bar_y = rect.min.y + 44.0;
    let bar_rect = Rect::from_min_size(
        Pos2::new(rect.min.x, bar_y),
        Vec2::new(rect.width().max(1.0), 3.0),
    );
    painter.rect_filled(bar_rect, 0.0, colors.border);
    let fill_frac = (pct / 100.0).clamp(0.0, 1.0) as f32;
    if fill_frac > 0.0 {
        let fill_rect = Rect::from_min_size(
            bar_rect.min,
            Vec2::new(bar_rect.width() * fill_frac, bar_rect.height()),
        );
        let bar_color = if pct <= 15.0 {
            colors.git_modified
        } else {
            colors.accent
        };
        painter.rect_filled(fill_rect, 0.0, bar_color);
    }

    let (rate, is_real) = win.burn_rate_pct_per_hour(now);
    let rate_text = if rate <= 0.001 {
        String::from("Ritmo: 0.00%/h")
    } else if is_real {
        format!("Ritmo: {rate:.2}%/h (snapshots)")
    } else {
        format!("Ritmo: {rate:.2}%/h (est. ventana)")
    };
    painter.text(
        Pos2::new(rect.min.x, rect.min.y + 60.0),
        egui::Align2::LEFT_CENTER,
        rate_text,
        small_font.clone(),
        colors.muted_text,
    );

    let (proj_text, reaches_reset, is_warning) = win.projection_summary(now);
    let proj_color = if is_warning {
        colors.git_modified
    } else if reaches_reset && rate > 0.001 {
        colors.accent
    } else {
        colors.muted_text
    };
    painter.text(
        Pos2::new(rect.min.x, rect.min.y + 76.0),
        egui::Align2::LEFT_CENTER,
        format!("Tiempo hasta 0%: {proj_text}"),
        small_font.clone(),
        proj_color,
    );
}

// --- Parser for `agy /usage` output in PTY TerminalGrid ---

struct ParsedWindow {
    remaining_pct: f64,
    refresh_in: Option<Duration>,
    refresh_label: String,
}

struct ParsedGroup {
    name: String,
    five_hour: Option<ParsedWindow>,
    weekly: Option<ParsedWindow>,
}

fn parse_agy_usage_from_grid(grid: &TerminalGrid) -> Vec<ParsedGroup> {
    let mut lines: Vec<String> = Vec::new();
    let sb = grid.scrollback_rows();
    let sb_take = sb.len().min(30);
    let sb_start = sb.len().saturating_sub(sb_take);
    for idx in sb_start..sb.len() {
        if let Some(row) = sb.get(idx) {
            lines.push(row_to_trimmed_string(row));
        }
    }
    for row in grid.screen_rows() {
        lines.push(row_to_trimmed_string(row));
    }

    // Quick reject if neither limit label appears anywhere in the buffer
    let has_usage_marker = lines.iter().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.contains("five hour limit")
            || lower.contains("5-hour limit")
            || lower.contains("weekly limit")
    });
    if !has_usage_marker {
        return Vec::new();
    }

    let mut groups: Vec<ParsedGroup> = Vec::new();
    let mut current_group_name = String::from("PLAN QUOTA");

    let mut i = 0usize;
    while i < lines.len() {
        let cleaned = clean_box_chars(&lines[i]);
        let lower = cleaned.to_ascii_lowercase();

        if is_model_group_header(&cleaned) {
            current_group_name = cleaned.to_ascii_uppercase();
            i += 1;
            continue;
        }

        let window_kind = if lower.contains("five hour limit") || lower.contains("5-hour limit") {
            Some(QuotaWindowKind::FiveHour)
        } else if lower.contains("weekly limit") {
            Some(QuotaWindowKind::Weekly)
        } else {
            None
        };

        if let Some(kind) = window_kind {
            let mut found_pct: Option<f64> = extract_percentage(&cleaned);
            let mut found_refresh: Option<(Option<Duration>, String)> =
                extract_refresh_time(&cleaned);

            let lookahead_end = (i + 5).min(lines.len());
            for j in (i + 1)..lookahead_end {
                let next_clean = clean_box_chars(&lines[j]);
                let next_lower = next_clean.to_ascii_lowercase();
                if is_model_group_header(&next_clean)
                    || next_lower.contains("five hour limit")
                    || next_lower.contains("5-hour limit")
                    || next_lower.contains("weekly limit")
                {
                    break;
                }
                if found_pct.is_none() {
                    found_pct = extract_percentage(&next_clean);
                }
                if found_refresh.is_none() {
                    found_refresh = extract_refresh_time(&next_clean);
                }
                if found_pct.is_some() && found_refresh.is_some() {
                    break;
                }
            }

            if let Some(pct) = found_pct {
                let (refresh_in, refresh_label) = found_refresh.unwrap_or((None, String::new()));
                let parsed_win = ParsedWindow {
                    remaining_pct: pct,
                    refresh_in,
                    refresh_label,
                };

                let pos = groups
                    .iter()
                    .position(|g| g.name.eq_ignore_ascii_case(&current_group_name));
                let target = if let Some(idx) = pos {
                    groups.get_mut(idx)
                } else {
                    groups.push(ParsedGroup {
                        name: current_group_name.clone(),
                        five_hour: None,
                        weekly: None,
                    });
                    groups.last_mut()
                };

                if let Some(grp) = target {
                    match kind {
                        QuotaWindowKind::FiveHour => grp.five_hour = Some(parsed_win),
                        QuotaWindowKind::Weekly => grp.weekly = Some(parsed_win),
                    }
                }
            }
        }

        i += 1;
    }

    groups
}

fn row_to_trimmed_string(row: &[Cell]) -> String {
    let mut last_non_space = 0usize;
    for (idx, cell) in row.iter().enumerate() {
        if cell.ch != ' ' && cell.ch != '\0' {
            last_non_space = idx + 1;
        }
    }
    let mut out = String::with_capacity(last_non_space);
    for cell in row.iter().take(last_non_space) {
        out.push(if cell.ch == '\0' { ' ' } else { cell.ch });
    }
    out
}

fn clean_box_chars(s: &str) -> String {
    let filtered: String = s
        .chars()
        .map(|c| {
            if matches!(
                c,
                '│' | '┃' | '─' | '━' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'
                    | '├' | '┤' | '┬' | '┴' | '┼' | '═' | '║' | '╔' | '╗' | '╚' | '╝'
                    | '╠' | '╣' | '╦' | '╩' | '╬' | '█' | '▓' | '▒' | '░' | '▪' | '■'
            ) {
                ' '
            } else {
                c
            }
        })
        .collect();
    filtered.trim().to_string()
}

fn is_model_group_header(cleaned: &str) -> bool {
    if cleaned.is_empty() || cleaned.len() > 48 {
        return false;
    }
    let upper = cleaned.to_ascii_uppercase();
    if !upper.contains("MODELS") {
        return false;
    }
    // Avoid matching prose sentences or limit lines
    if upper.contains("LIMIT") || upper.contains("REFRESH") || upper.contains('%') {
        return false;
    }
    cleaned.split_whitespace().count() <= 5
}

fn extract_percentage(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'%' && idx > 0 {
            let mut start = idx;
            while start > 0 {
                let prev = bytes[start - 1];
                if prev.is_ascii_digit() || prev == b'.' {
                    start -= 1;
                } else {
                    break;
                }
            }
            if start < idx {
                if let Ok(val) = s[start..idx].parse::<f64>() {
                    if val.is_finite() && (0.0..=100.0).contains(&val) {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn extract_refresh_time(s: &str) -> Option<(Option<Duration>, String)> {
    let lower = s.to_ascii_lowercase();
    let anchor = lower
        .find("refreshes in ")
        .map(|p| p + "refreshes in ".len())
        .or_else(|| lower.find("resets in ").map(|p| p + "resets in ".len()))?;

    let tail = s.get(anchor..)?.trim();
    if tail.is_empty() {
        return None;
    }

    let mut total_secs: u64 = 0;
    let mut parts: Vec<String> = Vec::new();

    for token in tail.split_whitespace() {
        let cleaned = token.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        if cleaned.len() < 2 {
            if !parts.is_empty() {
                break;
            }
            continue;
        }
        let unit = cleaned.as_bytes()[cleaned.len() - 1].to_ascii_lowercase();
        let num_str = &cleaned[..cleaned.len() - 1];
        if let Ok(n) = num_str.parse::<u64>() {
            match unit {
                b'd' => {
                    total_secs = total_secs.saturating_add(n.saturating_mul(86_400));
                    parts.push(format!("{n}d"));
                }
                b'h' => {
                    total_secs = total_secs.saturating_add(n.saturating_mul(3_600));
                    parts.push(format!("{n}h"));
                }
                b'm' => {
                    total_secs = total_secs.saturating_add(n.saturating_mul(60));
                    parts.push(format!("{n}m"));
                }
                b's' => {
                    total_secs = total_secs.saturating_add(n);
                    parts.push(format!("{n}s"));
                }
                _ => {
                    if !parts.is_empty() {
                        break;
                    }
                }
            }
        } else if !parts.is_empty() {
            break;
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some((Some(Duration::from_secs(total_secs)), parts.join(" ")))
    }
}

// --- UI & Formatting Helpers ---

fn draw_h_divider(ui: &mut egui::Ui, width: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter_at(rect)
        .hline(rect.x_range(), rect.min.y, Stroke::new(1.0_f32, color));
}

fn draw_flat_button(
    ui: &mut egui::Ui,
    rect: Rect,
    id_salt: &str,
    label: &str,
    font: &FontId,
    colors: &UiColors,
    accent_border: bool,
) -> bool {
    let resp = ui.interact(rect, ui.make_persistent_id(id_salt), Sense::click());
    let painter = ui.painter_at(rect);

    if resp.hovered() {
        ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
        painter.rect_filled(rect, 0.0, colors.row_hover_bg);
    }
    painter.rect_stroke(
        rect,
        0.0,
        Stroke::new(
            1.0_f32,
            if accent_border && resp.hovered() {
                colors.accent
            } else {
                colors.border
            },
        ),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font.clone(),
        if resp.hovered() {
            colors.header_text
        } else if accent_border {
            colors.accent
        } else {
            colors.muted_text
        },
    );

    resp.clicked()
}

fn prune_samples(samples: &mut VecDeque<UsageSample>, now: Instant) {
    while samples.len() > 2 {
        let remove = samples
            .front()
            .map(|s| now.duration_since(s.at) > BURN_RATE_WINDOW)
            .unwrap_or(false);
        if remove {
            samples.pop_front();
        } else {
            break;
        }
    }
}

fn calc_token_burn_rate(
    samples: &VecDeque<UsageSample>,
    current_tokens: u64,
    started_at: Instant,
    now: Instant,
) -> f64 {
    if let Some(oldest) = samples.front() {
        let elapsed_secs = now.duration_since(oldest.at).as_secs_f64();
        if elapsed_secs >= 5.0 && current_tokens > oldest.tokens {
            let delta = (current_tokens - oldest.tokens) as f64;
            return delta / (elapsed_secs / 60.0);
        }
    }
    let total_elapsed = now.duration_since(started_at).as_secs_f64();
    if total_elapsed >= 5.0 && current_tokens > 0 {
        (current_tokens as f64) / (total_elapsed / 60.0)
    } else {
        0.0
    }
}

fn count_row_chars(row: &[Cell]) -> u64 {
    let mut last_non_space = 0usize;
    for (idx, cell) in row.iter().enumerate() {
        if cell.ch != ' ' && cell.ch != '\0' {
            last_non_space = idx + 1;
        }
    }
    last_non_space as u64
}

fn hash_and_count_row(row: &[Cell]) -> (u64, u64) {
    let mut last_non_space = 0usize;
    for (idx, cell) in row.iter().enumerate() {
        if cell.ch != ' ' && cell.ch != '\0' {
            last_non_space = idx + 1;
        }
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for cell in row.iter().take(last_non_space) {
        hash ^= cell.ch as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash, last_non_space as u64)
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 10_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else if tokens >= 1_000 {
        format!("{:.2}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_rate(tokens_per_min: f64) -> String {
    if tokens_per_min < 0.5 {
        String::from("0 tok/m")
    } else if tokens_per_min >= 10_000.0 {
        format!("{:.1}k tok/m", tokens_per_min / 1_000.0)
    } else if tokens_per_min >= 1_000.0 {
        format!("{:.2}k tok/m", tokens_per_min / 1_000.0)
    } else {
        format!("{} tok/m", tokens_per_min.round() as u64)
    }
}

fn format_hours_duration(hours: f64) -> String {
    if !hours.is_finite() || hours <= 0.0 {
        return String::from("<1m");
    }
    let total_mins = (hours * 60.0).round() as u64;
    if total_mins < 1 {
        String::from("<1m")
    } else if total_mins >= 24 * 60 {
        let days = total_mins / (24 * 60);
        let rem_h = (total_mins % (24 * 60)) / 60;
        if days > 99 {
            String::from(">99d")
        } else {
            format!("~{days}d {rem_h}h")
        }
    } else if total_mins >= 60 {
        let h = total_mins / 60;
        let m = total_mins % 60;
        format!("~{h}h {m:02}m")
    } else {
        format!("~{total_mins}m")
    }
}

fn format_duration_short(dur: Duration) -> String {
    let total_mins = dur.as_secs() / 60;
    if total_mins == 0 {
        String::from("<1m")
    } else if total_mins >= 24 * 60 {
        let d = total_mins / (24 * 60);
        let h = (total_mins % (24 * 60)) / 60;
        format!("{d}d {h}h")
    } else if total_mins >= 60 {
        let h = total_mins / 60;
        let m = total_mins % 60;
        format!("{h}h {m:02}m")
    } else {
        format!("{total_mins}m")
    }
}

fn format_age_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}
