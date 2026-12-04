use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::{self, IoSlice};
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::res::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    Kill, Window,
};
use x11rb::protocol::Event;
use x11rb::reexports::x11rb_protocol::{parse_display, xauth};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use crate::health::SharedState;

const MIN_MAIN_WIDTH: u16 = 400;
const MIN_MAIN_HEIGHT: u16 = 380;
const MIN_LOGIN_WIDTH: u32 = 200;
const MIN_LOGIN_HEIGHT: u32 = 200;
const GEOMETRY_TOLERANCE_PX: i32 = 2;
const MAX_POPUP_ORIGIN_RECHECKS: u8 = 4;
const RETAINED_REAP_THRESHOLD: u32 = 48;
const RETAINED_REAP_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const RETAINED_REAP_NOOP_COOLDOWN: Duration = Duration::from_secs(60);
const RETAINED_REAP_FALLBACK_INTERVAL: Duration = Duration::from_secs(300);

// EWMH _NET_MOVERESIZE_WINDOW flags: NorthWest gravity (1) + X|Y|W|H (bits 8..11) + pager source (2 << 12).
const MOVERESIZE_FLAGS: u32 = 1 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (2 << 12);
const MOVE_ONLY_FLAGS: u32 = 1 | (1 << 8) | (1 << 9) | (2 << 12);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SizeHints {
    pub position: Option<(i32, i32)>,
    pub min_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
}

impl SizeHints {
    pub fn is_fixed_size(&self) -> bool {
        let fixed_w =
            matches!((self.min_width, self.max_width), (Some(a), Some(b)) if a > 0 && a == b);
        let fixed_h =
            matches!((self.min_height, self.max_height), (Some(a), Some(b)) if a > 0 && a == b);
        fixed_w && fixed_h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryWindowType {
    Normal,
    Dialog,
    Utility,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCandidate {
    pub window: Window,
    pub wm_class: String,
    pub primary_type: PrimaryWindowType,
    pub is_transient: bool,
    pub has_auxiliary_state: bool,
    pub width: u16,
    pub height: u16,
    pub hints: SizeHints,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitTargetKind {
    Main,
    LoginDialog,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FitSelection {
    pub window: Window,
    pub kind: FitTargetKind,
    pub geometry: TargetGeometry,
}

fn is_wechat_class(wm_class: &str) -> bool {
    wm_class.to_ascii_lowercase().contains("wechat")
}

fn is_main_window_size(width: u16, height: u16, hints: SizeHints) -> bool {
    let max_too_small = hints
        .max_width
        .is_some_and(|w| w > 0 && w < MIN_MAIN_WIDTH as u32)
        || hints
            .max_height
            .is_some_and(|h| h > 0 && h < MIN_MAIN_HEIGHT as u32);
    if max_too_small {
        return false;
    }
    let geom_ok = width >= MIN_MAIN_WIDTH && height >= MIN_MAIN_HEIGHT;
    let min_hints_ok = hints.min_width.unwrap_or(0) >= MIN_MAIN_WIDTH as u32
        && hints.min_height.unwrap_or(0) >= MIN_MAIN_HEIGHT as u32;
    geom_ok || min_hints_ok
}

fn is_main_window_candidate(cand: &WindowCandidate) -> bool {
    is_wechat_class(&cand.wm_class)
        && cand.primary_type == PrimaryWindowType::Normal
        && !cand.is_transient
        && !cand.has_auxiliary_state
        && !cand.hints.is_fixed_size()
        && is_main_window_size(cand.width, cand.height, cand.hints)
}

fn is_login_dialog_candidate(cand: &WindowCandidate) -> bool {
    if !is_wechat_class(&cand.wm_class)
        || !matches!(
            cand.primary_type,
            PrimaryWindowType::Normal | PrimaryWindowType::Dialog
        )
        || cand.is_transient
        || cand.has_auxiliary_state
        || !cand.hints.is_fixed_size()
    {
        return false;
    }
    let w = cand.hints.min_width.unwrap_or(cand.width as u32);
    let h = cand.hints.min_height.unwrap_or(cand.height as u32);
    w >= MIN_LOGIN_WIDTH && h >= MIN_LOGIN_HEIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
}

impl WorkArea {
    pub fn from_size(width: u16, height: u16) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

#[cfg(test)]
pub fn select_window_to_fit(
    candidates: &[WindowCandidate],
    tracked_main: Option<Window>,
    viewport_w: u16,
    viewport_h: u16,
) -> Option<FitSelection> {
    select_window_to_fit_in_workarea(
        candidates,
        tracked_main,
        WorkArea::from_size(viewport_w, viewport_h),
    )
}

pub fn select_window_to_fit_in_workarea(
    candidates: &[WindowCandidate],
    tracked_main: Option<Window>,
    workarea: WorkArea,
) -> Option<FitSelection> {
    let main_candidates: Vec<&WindowCandidate> = candidates
        .iter()
        .filter(|cand| is_main_window_candidate(cand))
        .collect();

    if !main_candidates.is_empty() {
        let chosen = tracked_main
            .and_then(|id| main_candidates.iter().copied().find(|c| c.window == id))
            .unwrap_or(main_candidates[0]);
        return Some(FitSelection {
            window: chosen.window,
            kind: FitTargetKind::Main,
            geometry: compute_window_geometry_in_workarea(
                workarea,
                chosen.width,
                chosen.height,
                chosen.hints,
            ),
        });
    }

    let mut best_login: Option<(&WindowCandidate, u64)> = None;
    for cand in candidates.iter().filter(|c| is_login_dialog_candidate(c)) {
        let w = cand.hints.min_width.unwrap_or(cand.width as u32) as u64;
        let h = cand.hints.min_height.unwrap_or(cand.height as u32) as u64;
        let area = w.saturating_mul(h);
        if best_login.is_none_or(|(_, best_area)| area > best_area) {
            best_login = Some((cand, area));
        }
    }

    best_login.map(|(chosen, _)| FitSelection {
        window: chosen.window,
        kind: FitTargetKind::LoginDialog,
        geometry: compute_window_geometry_in_workarea(
            workarea,
            chosen.width,
            chosen.height,
            chosen.hints,
        ),
    })
}

#[cfg(test)]
pub fn compute_window_geometry(
    viewport_w: u16,
    viewport_h: u16,
    current_w: u16,
    current_h: u16,
    hints: SizeHints,
) -> TargetGeometry {
    compute_window_geometry_in_workarea(
        WorkArea::from_size(viewport_w, viewport_h),
        current_w,
        current_h,
        hints,
    )
}

pub fn compute_window_geometry_in_workarea(
    workarea: WorkArea,
    current_w: u16,
    current_h: u16,
    hints: SizeHints,
) -> TargetGeometry {
    if hints.is_fixed_size() {
        let w = hints
            .min_width
            .unwrap_or(current_w as u32)
            .min(workarea.width as u32);
        let h = hints
            .min_height
            .unwrap_or(current_h as u32)
            .min(workarea.height as u32);
        let x = workarea.x + ((workarea.width as i32) - (w as i32)).max(0) / 2;
        let y = workarea.y + ((workarea.height as i32) - (h as i32)).max(0) / 2;
        return TargetGeometry {
            x,
            y,
            width: w.max(1),
            height: h.max(1),
        };
    }

    let mut w = workarea.width as u32;
    let mut h = workarea.height as u32;
    if let Some(min_w) = hints.min_width {
        w = w.max(min_w.min(workarea.width as u32));
    }
    if let Some(min_h) = hints.min_height {
        h = h.max(min_h.min(workarea.height as u32));
    }
    if let Some(max_w) = hints.max_width.filter(|&v| v > 0) {
        w = w.min(max_w);
    }
    if let Some(max_h) = hints.max_height.filter(|&v| v > 0) {
        h = h.min(max_h);
    }

    TargetGeometry {
        x: workarea.x,
        y: workarea.y,
        width: w.max(1),
        height: h.max(1),
    }
}

pub fn geometry_matches(
    abs_x: i32,
    abs_y: i32,
    width: u16,
    height: u16,
    target: TargetGeometry,
) -> bool {
    (abs_x - target.x).abs() <= GEOMETRY_TOLERANCE_PX
        && (abs_y - target.y).abs() <= GEOMETRY_TOLERANCE_PX
        && (width as i32 - target.width as i32).abs() <= GEOMETRY_TOLERANCE_PX
        && (height as i32 - target.height as i32).abs() <= GEOMETRY_TOLERANCE_PX
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaximizedState {
    pub horz: bool,
    pub vert: bool,
}

impl MaximizedState {
    pub fn both(self) -> bool {
        self.horz && self.vert
    }

    pub fn any(self) -> bool {
        self.horz || self.vert
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitAction {
    None,
    Maximize,
    ClearMaximizedAndMoveResize(TargetGeometry),
}

pub fn plan_fit_action(
    selection: FitSelection,
    workarea: WorkArea,
    abs_x: i32,
    abs_y: i32,
    width: u16,
    height: u16,
    maximized: MaximizedState,
) -> FitAction {
    match selection.kind {
        FitTargetKind::Main => {
            let fills_workarea = selection.geometry.x == workarea.x
                && selection.geometry.y == workarea.y
                && selection.geometry.width >= workarea.width as u32
                && selection.geometry.height >= workarea.height as u32;
            if fills_workarea {
                // selkies-wm promotes unmaximized borderless output-sized windows to
                // Layer::Fullscreen while focused, hiding non-focused utility popups behind them.
                if maximized.both() {
                    FitAction::None
                } else {
                    FitAction::Maximize
                }
            } else {
                let respects_cap = width as u32 <= selection.geometry.width
                    && height as u32 <= selection.geometry.height;
                if !maximized.any()
                    && respects_cap
                    && geometry_matches(abs_x, abs_y, width, height, selection.geometry)
                {
                    FitAction::None
                } else {
                    FitAction::ClearMaximizedAndMoveResize(selection.geometry)
                }
            }
        }
        FitTargetKind::LoginDialog => {
            if !maximized.any() && geometry_matches(abs_x, abs_y, width, height, selection.geometry)
            {
                FitAction::None
            } else {
                FitAction::ClearMaximizedAndMoveResize(selection.geometry)
            }
        }
    }
}

pub fn is_selkies_wm(has_check_window_timestamp: bool, has_ob_version: bool) -> bool {
    has_check_window_timestamp && !has_ob_version
}

pub fn compute_utility_popup_position(
    abs_x: i32,
    abs_y: i32,
    width: u16,
    height: u16,
    hints: SizeHints,
    workarea: WorkArea,
) -> Option<(i32, i32)> {
    // selkies-wm queries WM_NORMAL_HINTS with type WM_NORMAL_HINTS instead of WM_SIZE_HINTS,
    // dropping Qt XCB's USPosition/PPosition and placing newly mapped utility popups at the
    // workarea origin.
    if (abs_x - workarea.x).abs() > GEOMETRY_TOLERANCE_PX
        || (abs_y - workarea.y).abs() > GEOMETRY_TOLERANCE_PX
    {
        return None;
    }
    let (hint_x, hint_y) = hints.position?;
    if hint_x == 0 && hint_y == 0 {
        return None;
    }
    let max_x = (workarea.x + workarea.width as i32 - width as i32).max(workarea.x);
    let max_y = (workarea.y + workarea.height as i32 - height as i32).max(workarea.y);
    let x = hint_x.clamp(workarea.x, max_x);
    let y = hint_y.clamp(workarea.y, max_y);
    if (x - workarea.x).abs() <= GEOMETRY_TOLERANCE_PX
        && (y - workarea.y).abs() <= GEOMETRY_TOLERANCE_PX
    {
        return None;
    }
    Some((x, y))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupTrackState {
    Settled,
    PendingAtOrigin { checks: u8 },
}

#[derive(Debug, Default)]
pub struct UtilityPopupTracker {
    states: HashMap<Window, PopupTrackState>,
}

impl UtilityPopupTracker {
    pub fn retain_present(&mut self, windows: &[Window]) {
        self.states.retain(|w, _| windows.contains(w));
    }

    pub fn clear(&mut self) {
        self.states.clear();
    }

    pub fn invalidate(&mut self, window: Window) -> bool {
        self.states.remove(&window).is_some()
    }

    pub fn has_pending(&self) -> bool {
        self.states
            .values()
            .any(|state| matches!(state, PopupTrackState::PendingAtOrigin { .. }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate(
        &mut self,
        window: Window,
        abs_x: i32,
        abs_y: i32,
        width: u16,
        height: u16,
        hints: SizeHints,
        workarea: WorkArea,
    ) -> Option<(i32, i32)> {
        let checks = match self.states.get(&window).copied() {
            Some(PopupTrackState::Settled) => return None,
            Some(PopupTrackState::PendingAtOrigin { checks }) => checks,
            None => 0,
        };

        let at_origin = (abs_x - workarea.x).abs() <= GEOMETRY_TOLERANCE_PX
            && (abs_y - workarea.y).abs() <= GEOMETRY_TOLERANCE_PX;
        if !at_origin {
            self.states.insert(window, PopupTrackState::Settled);
            return None;
        }

        if checks >= MAX_POPUP_ORIGIN_RECHECKS {
            self.states.insert(window, PopupTrackState::Settled);
            return None;
        }

        let desired = compute_utility_popup_position(abs_x, abs_y, width, height, hints, workarea);
        let next_checks = checks + 1;
        let next_state = if next_checks >= MAX_POPUP_ORIGIN_RECHECKS {
            PopupTrackState::Settled
        } else {
            PopupTrackState::PendingAtOrigin {
                checks: next_checks,
            }
        };
        self.states.insert(window, next_state);
        desired
    }
}

struct DeadlineStream {
    inner: DefaultStream,
    deadline: Instant,
}

impl Stream for DeadlineStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut events: libc::c_short = 0;
        if mode.readable() {
            events |= libc::POLLIN;
        }
        if mode.writable() {
            events |= libc::POLLOUT;
        }
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "X11 health probe timed out",
                ));
            }
            let timeout_ms =
                remaining.as_millis().max(1).min(libc::c_int::MAX as u128) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: self.inner.as_raw_fd(),
                events,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                return Ok(());
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "X11 health probe timed out",
                ));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        self.inner.write(buf, fds)
    }

    fn write_vectored(
        &self,
        bufs: &[IoSlice<'_>],
        fds: &mut Vec<RawFdContainer>,
    ) -> io::Result<usize> {
        self.inner.write_vectored(bufs, fds)
    }
}

fn probe_stream_with_deadline(
    stream: DefaultStream,
    screen_index: usize,
    auth_name: Vec<u8>,
    auth_data: Vec<u8>,
    deadline: Instant,
) -> std::result::Result<(), String> {
    let timed = DeadlineStream {
        inner: stream,
        deadline,
    };
    let conn =
        RustConnection::connect_to_stream_with_auth_info(timed, screen_index, auth_name, auth_data)
            .map_err(|e| format!("X11 connect failed: {e}"))?;
    conn.get_input_focus()
        .map_err(|e| format!("X11 round-trip failed: {e}"))?
        .reply()
        .map_err(|e| format!("X11 reply failed: {e}"))?;
    Ok(())
}

pub fn probe_new_client(timeout: Duration) -> std::result::Result<(), String> {
    let deadline = Instant::now() + timeout;
    let parsed = parse_display::parse_display(None).map_err(|e| format!("invalid DISPLAY: {e}"))?;
    let screen_index = parsed.screen as usize;
    let mut last_err = None;
    for addr in parsed.connect_instruction() {
        match DefaultStream::connect(&addr) {
            Ok((stream, (family, address))) => {
                let (auth_name, auth_data) = xauth::get_auth(family, &address, parsed.display)
                    .unwrap_or(None)
                    .unwrap_or_default();
                return probe_stream_with_deadline(
                    stream,
                    screen_index,
                    auth_name,
                    auth_data,
                    deadline,
                );
            }
            Err(err) => last_err = Some(err.to_string()),
        }
    }
    Err(format!(
        "X11 socket connect failed: {}",
        last_err.unwrap_or_else(|| "no address to connect to".to_string())
    ))
}

#[derive(Debug, Default)]
struct RetainedClientReaper {
    last_check: Option<Instant>,
    last_reap: Option<Instant>,
    noop_backoff: bool,
}

impl RetainedClientReaper {
    fn due_for_check(&self, now: Instant, has_xres: bool) -> bool {
        let interval = if has_xres {
            RETAINED_REAP_CHECK_INTERVAL
        } else {
            RETAINED_REAP_FALLBACK_INTERVAL
        };
        self.last_check
            .is_none_or(|t| now.saturating_duration_since(t) >= interval)
    }

    fn should_reap(&self, now: Instant, client_count: Option<u32>) -> bool {
        if let Some(count) = client_count {
            if count < RETAINED_REAP_THRESHOLD {
                return false;
            }
            let cooldown = if self.noop_backoff {
                RETAINED_REAP_NOOP_COOLDOWN
            } else {
                RETAINED_REAP_CHECK_INTERVAL
            };
            self.last_reap
                .is_none_or(|t| now.saturating_duration_since(t) >= cooldown)
        } else {
            self.last_reap
                .is_none_or(|t| now.saturating_duration_since(t) >= RETAINED_REAP_FALLBACK_INTERVAL)
        }
    }

    fn record_check(&mut self, now: Instant) {
        self.last_check = Some(now);
    }

    fn record_reap(&mut self, now: Instant, freed: u32) {
        self.last_reap = Some(now);
        self.noop_backoff = freed == 0;
    }
}

pub fn spawn_watcher(
    state: Arc<SharedState>,
    window_autofit: bool,
    _show_tray: bool,
) -> Result<JoinHandle<()>> {
    let handle = std::thread::Builder::new()
        .name("x11-autofit".to_string())
        .spawn(move || watcher_loop(state, window_autofit))?;
    Ok(handle)
}

pub fn fit_once(_show_tray: bool) -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms::intern(&conn)?;
    let mut tracked_main = None;
    let mut centered_dialogs = HashSet::new();
    let mut popup_tracker = UtilityPopupTracker::default();
    let mut cached_wm = None;
    let _ = fit_wechat_windows(
        &conn,
        root,
        &atoms,
        true,
        true,
        &mut tracked_main,
        &mut centered_dialogs,
        &mut popup_tracker,
        &mut cached_wm,
    );
    Ok(())
}

fn watcher_loop(state: Arc<SharedState>, window_autofit: bool) {
    while !state.shutdown.load(Ordering::Relaxed) {
        match x11rb::connect(None) {
            Ok((conn, screen_num)) => {
                if let Err(err) = run_connected_loop(&conn, screen_num, &state, window_autofit) {
                    eprintln!("[wechat-x11] Disconnected from X11: {err}");
                }
                state.set_display_state(false, None);
            }
            Err(_) => {
                state.set_display_state(false, None);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn query_x11_client_count(conn: &RustConnection) -> Option<u32> {
    let reply = conn.res_query_clients().ok()?.reply().ok()?;
    u32::try_from(reply.clients.len()).ok()
}

fn maybe_reap_retained_clients(
    conn: &RustConnection,
    state: &SharedState,
    has_xres: bool,
    reaper: &mut RetainedClientReaper,
) {
    let now = Instant::now();
    if !reaper.due_for_check(now, has_xres) {
        return;
    }
    reaper.record_check(now);

    let before = if has_xres {
        let count = query_x11_client_count(conn);
        state.set_x11_clients(count);
        count
    } else {
        None
    };

    if !reaper.should_reap(now, before) {
        return;
    }

    // Selkies's seat_desktop_windows_blocking opens short-lived X11 connections with
    // RetainTemporary close-down mode, leaking Xvfb client slots after socket close;
    // KillClient(AllTemporary) reaps only already-disconnected RetainTemporary clients.
    let reaped = conn
        .kill_client(Kill::ALL_TEMPORARY)
        .ok()
        .and_then(|cookie| cookie.check().ok())
        .is_some();
    if !reaped {
        reaper.record_reap(now, 0);
        return;
    }

    if let Some(before_count) = before {
        let after = query_x11_client_count(conn);
        state.set_x11_clients(after);
        let freed = after
            .map(|after_count| before_count.saturating_sub(after_count))
            .unwrap_or(0);
        reaper.record_reap(now, freed);
        if freed > 0 {
            if let Some(after_count) = after {
                eprintln!(
                    "[wechat-x11] Reaped {freed} retained temporary X11 client(s) ({before_count} -> {after_count})"
                );
            }
        }
    } else {
        reaper.record_reap(now, 0);
    }
}

fn run_connected_loop(
    conn: &RustConnection,
    screen_num: usize,
    state: &SharedState,
    window_autofit: bool,
) -> Result<()> {
    let root = conn.setup().roots[screen_num].root;
    let atoms = Atoms::intern(conn)?;
    let has_xres = conn
        .res_query_version(1, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();
    let mut reaper = RetainedClientReaper::default();

    let _ = conn.randr_select_input(root, NotifyMask::SCREEN_CHANGE);
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
    )?;
    conn.flush()?;

    let mut last_workarea: Option<WorkArea> = None;
    let mut last_fit = Instant::now() - Duration::from_secs(10);
    let mut pending_fit = false;
    let mut pending_recenter = false;
    let mut tracked_main: Option<Window> = None;
    let mut centered_dialogs: HashSet<Window> = HashSet::new();
    let mut popup_tracker = UtilityPopupTracker::default();
    let mut cached_wm: Option<Window> = None;

    while !state.shutdown.load(Ordering::Relaxed) {
        let explicit_fit = state.fit_requested.swap(false, Ordering::SeqCst);
        let mut client_list_changed = false;
        let mut popup_lifecycle_event = false;
        let mut viewport_changed = false;
        if explicit_fit {
            pending_fit = true;
            pending_recenter = true;
        }

        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::RandrScreenChangeNotify(_) => {
                    if window_autofit {
                        pending_fit = true;
                        viewport_changed = true;
                    }
                }
                Event::PropertyNotify(ev) if ev.atom == atoms.net_client_list => {
                    if window_autofit {
                        pending_fit = true;
                        client_list_changed = true;
                    }
                }
                Event::PropertyNotify(ev) if ev.atom == atoms.net_workarea => {
                    if window_autofit {
                        pending_fit = true;
                        viewport_changed = true;
                    }
                }
                Event::PropertyNotify(ev) if ev.atom == atoms.net_supporting_wm_check => {
                    cached_wm = None;
                }
                Event::UnmapNotify(ev) => {
                    popup_lifecycle_event |= popup_tracker.invalidate(ev.window);
                }
                Event::DestroyNotify(ev) => {
                    popup_lifecycle_event |= popup_tracker.invalidate(ev.window);
                }
                Event::ReparentNotify(ev) => {
                    popup_lifecycle_event |= popup_tracker.invalidate(ev.window);
                }
                Event::MapNotify(ev) => {
                    popup_lifecycle_event |= popup_tracker.invalidate(ev.window);
                }
                _ => {}
            }
        }

        if let Ok(geom) = conn.get_geometry(root)?.reply() {
            let workarea = read_workarea(conn, root, &atoms, geom.width, geom.height);
            state.set_display_state(true, Some((workarea.width, workarea.height)));
            if last_workarea != Some(workarea) {
                last_workarea = Some(workarea);
                if window_autofit {
                    pending_fit = true;
                    viewport_changed = true;
                }
            }
        }

        maybe_reap_retained_clients(conn, state, has_xres, &mut reaper);

        if viewport_changed {
            centered_dialogs.clear();
            pending_recenter = true;
        }

        let run_full_fit =
            pending_fit && (explicit_fit || last_fit.elapsed() >= Duration::from_millis(350));
        if run_full_fit {
            let _ = fit_wechat_windows(
                conn,
                root,
                &atoms,
                explicit_fit,
                pending_recenter,
                &mut tracked_main,
                &mut centered_dialogs,
                &mut popup_tracker,
                &mut cached_wm,
            );
            last_fit = Instant::now();
            pending_fit = false;
            pending_recenter = false;
        } else if window_autofit
            && (client_list_changed || popup_lifecycle_event || popup_tracker.has_pending())
        {
            let _ =
                reposition_utility_popups(conn, root, &atoms, &mut popup_tracker, &mut cached_wm);
        }

        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

struct Atoms {
    net_client_list: Atom,
    net_workarea: Atom,
    net_supporting_wm_check: Atom,
    ob_version: Atom,
    net_wm_window_type: Atom,
    net_wm_window_type_normal: Atom,
    net_wm_window_type_dialog: Atom,
    net_wm_window_type_utility: Atom,
    kde_net_wm_window_type_override: Atom,
    net_active_window: Atom,
    net_moveresize_window: Atom,
    net_wm_state: Atom,
    net_wm_state_maximized_horz: Atom,
    net_wm_state_maximized_vert: Atom,
    net_wm_state_skip_taskbar: Atom,
    net_wm_state_skip_pager: Atom,
    net_wm_state_modal: Atom,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Result<Self> {
        let intern =
            |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        Ok(Self {
            net_client_list: intern(b"_NET_CLIENT_LIST")?,
            net_workarea: intern(b"_NET_WORKAREA")?,
            net_supporting_wm_check: intern(b"_NET_SUPPORTING_WM_CHECK")?,
            ob_version: intern(b"_OB_VERSION")?,
            net_wm_window_type: intern(b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_normal: intern(b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            net_wm_window_type_dialog: intern(b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            net_wm_window_type_utility: intern(b"_NET_WM_WINDOW_TYPE_UTILITY")?,
            kde_net_wm_window_type_override: intern(b"_KDE_NET_WM_WINDOW_TYPE_OVERRIDE")?,
            net_active_window: intern(b"_NET_ACTIVE_WINDOW")?,
            net_moveresize_window: intern(b"_NET_MOVERESIZE_WINDOW")?,
            net_wm_state: intern(b"_NET_WM_STATE")?,
            net_wm_state_maximized_horz: intern(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_wm_state_maximized_vert: intern(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_skip_taskbar: intern(b"_NET_WM_STATE_SKIP_TASKBAR")?,
            net_wm_state_skip_pager: intern(b"_NET_WM_STATE_SKIP_PAGER")?,
            net_wm_state_modal: intern(b"_NET_WM_STATE_MODAL")?,
        })
    }
}

fn read_client_list(conn: &RustConnection, root: Window, atoms: &Atoms) -> Result<Vec<Window>> {
    let prop = conn
        .get_property(
            false,
            root,
            atoms.net_client_list,
            AtomEnum::WINDOW,
            0,
            1024,
        )?
        .reply()?;
    Ok(prop.value32().map(|it| it.collect()).unwrap_or_default())
}

fn read_workarea(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    fallback_w: u16,
    fallback_h: u16,
) -> WorkArea {
    let vals: Vec<u32> = conn
        .get_property(false, root, atoms.net_workarea, AtomEnum::CARDINAL, 0, 4)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default();
    if vals.len() >= 4 && vals[2] > 0 && vals[3] > 0 {
        WorkArea {
            x: vals[0] as i32,
            y: vals[1] as i32,
            width: vals[2].min(u16::MAX as u32) as u16,
            height: vals[3].min(u16::MAX as u32) as u16,
        }
    } else {
        WorkArea::from_size(fallback_w, fallback_h)
    }
}

fn detect_selkies_wm(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    cached_wm: &mut Option<Window>,
) -> bool {
    let check_win = conn
        .get_property(
            false,
            root,
            atoms.net_supporting_wm_check,
            AtomEnum::WINDOW,
            0,
            1,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .filter(|&w| w != 0);
    let Some(check_win) = check_win else {
        *cached_wm = None;
        return false;
    };
    if *cached_wm == Some(check_win) {
        return true;
    }
    let has_check_window_timestamp = conn
        .intern_atom(true, b"_SELKIES_WM_TIMESTAMP")
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .filter(|&atom| atom != 0)
        .and_then(|ts_atom| {
            conn.get_property(false, check_win, ts_atom, AtomEnum::INTEGER, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
        })
        .is_some_and(|reply| reply.type_ == u32::from(AtomEnum::INTEGER));
    let has_ob_version = conn
        .get_property(false, root, atoms.ob_version, AtomEnum::ANY, 0, 16)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| !r.value.is_empty());
    let result = is_selkies_wm(has_check_window_timestamp, has_ob_version);
    *cached_wm = result.then_some(check_win);
    result
}

fn reposition_utility_popups_for_candidates(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    candidates: &[WindowCandidate],
    workarea: WorkArea,
    selkies_wm: bool,
    popup_tracker: &mut UtilityPopupTracker,
) -> bool {
    if !selkies_wm {
        popup_tracker.clear();
        return false;
    }
    let eligible: Vec<Window> = candidates
        .iter()
        .filter(|c| c.primary_type == PrimaryWindowType::Utility)
        .map(|c| c.window)
        .collect();
    popup_tracker.retain_present(&eligible);

    let mut moved_any = false;
    for cand in candidates
        .iter()
        .filter(|c| c.primary_type == PrimaryWindowType::Utility)
    {
        let Some(coords) = conn
            .translate_coordinates(cand.window, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if let Some((x, y)) = popup_tracker.evaluate(
            cand.window,
            coords.dst_x as i32,
            coords.dst_y as i32,
            cand.width,
            cand.height,
            cand.hints,
            workarea,
        ) {
            move_window(conn, root, cand.window, x, y, atoms);
            moved_any = true;
        }
    }
    moved_any
}

fn reposition_utility_popups(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    popup_tracker: &mut UtilityPopupTracker,
    cached_wm: &mut Option<Window>,
) -> Result<()> {
    let selkies_wm = detect_selkies_wm(conn, root, atoms, cached_wm);
    if !selkies_wm {
        popup_tracker.clear();
        return Ok(());
    }
    let windows = read_client_list(conn, root, atoms)?;
    let root_geom = conn.get_geometry(root)?.reply()?;
    let workarea = read_workarea(conn, root, atoms, root_geom.width, root_geom.height);

    let mut candidates = Vec::new();
    for win in windows {
        let Ok(wm_class) = read_wm_class(conn, win) else {
            continue;
        };
        if !is_wechat_class(&wm_class) {
            continue;
        }
        let Ok(primary_type) = read_primary_window_type(conn, win, atoms) else {
            continue;
        };
        if primary_type != PrimaryWindowType::Utility {
            continue;
        }
        let Ok(geom) = conn.get_geometry(win)?.reply() else {
            continue;
        };
        let hints = read_size_hints(conn, win).unwrap_or_default();
        candidates.push(WindowCandidate {
            window: win,
            wm_class,
            primary_type,
            is_transient: false,
            has_auxiliary_state: false,
            width: geom.width,
            height: geom.height,
            hints,
        });
    }

    if reposition_utility_popups_for_candidates(
        conn,
        root,
        atoms,
        &candidates,
        workarea,
        selkies_wm,
        popup_tracker,
    ) {
        conn.flush()?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fit_wechat_windows(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    raise: bool,
    recenter_dialogs: bool,
    tracked_main: &mut Option<Window>,
    centered_dialogs: &mut HashSet<Window>,
    popup_tracker: &mut UtilityPopupTracker,
    cached_wm: &mut Option<Window>,
) -> Result<()> {
    let root_geom = conn.get_geometry(root)?.reply()?;
    let workarea = read_workarea(conn, root, atoms, root_geom.width, root_geom.height);
    let selkies_wm = detect_selkies_wm(conn, root, atoms, cached_wm);
    let windows = read_client_list(conn, root, atoms)?;
    centered_dialogs.retain(|w| windows.contains(w));
    if tracked_main.is_some_and(|w| !windows.contains(&w)) {
        *tracked_main = None;
    }

    let mut candidates = Vec::new();
    for win in windows {
        let Ok(wm_class) = read_wm_class(conn, win) else {
            continue;
        };
        if !is_wechat_class(&wm_class) {
            continue;
        }
        let Ok(geom) = conn.get_geometry(win)?.reply() else {
            continue;
        };
        let Ok(primary_type) = read_primary_window_type(conn, win, atoms) else {
            continue;
        };
        let is_transient = is_transient_window(conn, win).unwrap_or(false);
        let has_auxiliary_state = has_auxiliary_wm_state(conn, win, atoms).unwrap_or(false);
        let hints = read_size_hints(conn, win).unwrap_or_default();
        candidates.push(WindowCandidate {
            window: win,
            wm_class,
            primary_type,
            is_transient,
            has_auxiliary_state,
            width: geom.width,
            height: geom.height,
            hints,
        });
    }

    let moved_popup = reposition_utility_popups_for_candidates(
        conn,
        root,
        atoms,
        &candidates,
        workarea,
        selkies_wm,
        popup_tracker,
    );

    let Some(selection) = select_window_to_fit_in_workarea(&candidates, *tracked_main, workarea)
    else {
        if moved_popup {
            conn.flush()?;
        }
        return Ok(());
    };

    match selection.kind {
        FitTargetKind::Main => {
            *tracked_main = Some(selection.window);
        }
        FitTargetKind::LoginDialog => {
            if !recenter_dialogs && centered_dialogs.contains(&selection.window) {
                if moved_popup {
                    conn.flush()?;
                }
                return Ok(());
            }
            centered_dialogs.insert(selection.window);
        }
    }

    let Ok(geom) = conn.get_geometry(selection.window)?.reply() else {
        if moved_popup {
            conn.flush()?;
        }
        return Ok(());
    };
    let (abs_x, abs_y) = conn
        .translate_coordinates(selection.window, root, 0, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|r| (r.dst_x as i32, r.dst_y as i32))
        .unwrap_or((geom.x as i32, geom.y as i32));
    let maximized = read_maximized_state(conn, selection.window, atoms).unwrap_or_default();

    match plan_fit_action(
        selection,
        workarea,
        abs_x,
        abs_y,
        geom.width,
        geom.height,
        maximized,
    ) {
        FitAction::None => {}
        FitAction::Maximize => {
            set_maximized_state(conn, root, selection.window, atoms);
        }
        FitAction::ClearMaximizedAndMoveResize(target) => {
            clear_maximized_state(conn, root, selection.window, atoms);
            moveresize_window(conn, root, selection.window, target, atoms);
        }
    }
    if raise {
        let _ = conn.map_window(selection.window);
        activate_window(conn, root, selection.window, atoms);
    }
    conn.flush()?;
    Ok(())
}

fn read_wm_class(conn: &RustConnection, win: Window) -> Result<String> {
    let class_reply = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?
        .reply()?;
    Ok(String::from_utf8_lossy(&class_reply.value).into_owned())
}

fn classify_window_types(
    types: &[Atom],
    normal: Atom,
    dialog: Atom,
    utility: Atom,
    kde_override: Atom,
) -> PrimaryWindowType {
    // Qt prepends _KDE_NET_WM_WINDOW_TYPE_OVERRIDE on frameless windows before the EWMH type.
    match types.iter().copied().find(|&t| t != kde_override) {
        None => PrimaryWindowType::Normal,
        Some(t) if t == normal => PrimaryWindowType::Normal,
        Some(t) if t == dialog => PrimaryWindowType::Dialog,
        Some(t) if t == utility => PrimaryWindowType::Utility,
        Some(_) => PrimaryWindowType::Other,
    }
}

fn read_primary_window_type(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
) -> Result<PrimaryWindowType> {
    let type_reply = conn
        .get_property(false, win, atoms.net_wm_window_type, AtomEnum::ATOM, 0, 16)?
        .reply()?;
    let types: Vec<Atom> = type_reply
        .value32()
        .map(|it| it.collect())
        .unwrap_or_default();
    Ok(classify_window_types(
        &types,
        atoms.net_wm_window_type_normal,
        atoms.net_wm_window_type_dialog,
        atoms.net_wm_window_type_utility,
        atoms.kde_net_wm_window_type_override,
    ))
}

fn is_transient_window(conn: &RustConnection, win: Window) -> Result<bool> {
    let reply = conn
        .get_property(
            false,
            win,
            AtomEnum::WM_TRANSIENT_FOR,
            AtomEnum::WINDOW,
            0,
            4,
        )?
        .reply()?;
    Ok(reply
        .value32()
        .and_then(|mut it| it.next())
        .is_some_and(|parent| parent != 0))
}

fn has_auxiliary_wm_state(conn: &RustConnection, win: Window, atoms: &Atoms) -> Result<bool> {
    let reply = conn
        .get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32)?
        .reply()?;
    Ok(reply.value32().is_some_and(|mut states| {
        states.any(|s| {
            s == atoms.net_wm_state_skip_taskbar
                || s == atoms.net_wm_state_skip_pager
                || s == atoms.net_wm_state_modal
        })
    }))
}

fn read_maximized_state(
    conn: &RustConnection,
    win: Window,
    atoms: &Atoms,
) -> Result<MaximizedState> {
    let reply = conn
        .get_property(false, win, atoms.net_wm_state, AtomEnum::ATOM, 0, 32)?
        .reply()?;
    let Some(states) = reply.value32() else {
        return Ok(MaximizedState::default());
    };
    let mut maximized = MaximizedState::default();
    for state in states {
        if state == atoms.net_wm_state_maximized_horz {
            maximized.horz = true;
        } else if state == atoms.net_wm_state_maximized_vert {
            maximized.vert = true;
        }
    }
    Ok(maximized)
}

fn parse_size_hints(vals: &[u32]) -> SizeHints {
    if vals.is_empty() {
        return SizeHints::default();
    }
    let flags = vals[0];
    let has_pos = (flags & ((1 << 0) | (1 << 2))) != 0 && vals.len() >= 3;
    let has_min = (flags & (1 << 4)) != 0 && vals.len() >= 7;
    let has_max = (flags & (1 << 5)) != 0 && vals.len() >= 9;
    SizeHints {
        position: has_pos.then(|| (vals[1] as i32, vals[2] as i32)),
        min_width: has_min.then(|| vals[5]),
        min_height: has_min.then(|| vals[6]),
        max_width: has_max.then(|| vals[7]),
        max_height: has_max.then(|| vals[8]),
    }
}

fn read_size_hints(conn: &RustConnection, win: Window) -> Result<SizeHints> {
    let reply = conn
        .get_property(
            false,
            win,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        )?
        .reply()?;
    let vals: Vec<u32> = reply.value32().map(|it| it.collect()).unwrap_or_default();
    Ok(parse_size_hints(&vals))
}

fn move_window(conn: &RustConnection, root: Window, win: Window, x: i32, y: i32, atoms: &Atoms) {
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_moveresize_window,
        [MOVE_ONLY_FLAGS, x.max(0) as u32, y.max(0) as u32, 0, 0],
    );
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
}

fn moveresize_window(
    conn: &RustConnection,
    root: Window,
    win: Window,
    target: TargetGeometry,
    atoms: &Atoms,
) {
    // Use EWMH _NET_MOVERESIZE_WINDOW with NorthWest gravity so Openbox does not drift StaticGravity Qt frames.
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_moveresize_window,
        [
            MOVERESIZE_FLAGS,
            target.x.max(0) as u32,
            target.y.max(0) as u32,
            target.width,
            target.height,
        ],
    );
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
}

fn set_maximized_state(conn: &RustConnection, root: Window, win: Window, atoms: &Atoms) {
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_wm_state,
        [
            1,
            atoms.net_wm_state_maximized_horz,
            atoms.net_wm_state_maximized_vert,
            2,
            0,
        ],
    );
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
}

fn clear_maximized_state(conn: &RustConnection, root: Window, win: Window, atoms: &Atoms) {
    let ev = ClientMessageEvent::new(
        32,
        win,
        atoms.net_wm_state,
        [
            0,
            atoms.net_wm_state_maximized_horz,
            atoms.net_wm_state_maximized_vert,
            1,
            0,
        ],
    );
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
}

fn activate_window(conn: &RustConnection, root: Window, win: Window, atoms: &Atoms) {
    let ev = ClientMessageEvent::new(32, win, atoms.net_active_window, [1, 0, 0, 0, 0]);
    let _ = conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_resizable_main_window_to_full_viewport() {
        let geom = compute_window_geometry(3816, 1744, 1908, 872, SizeHints::default());
        assert_eq!(
            geom,
            TargetGeometry {
                x: 0,
                y: 0,
                width: 3816,
                height: 1744,
            }
        );
    }

    #[test]
    fn centers_fixed_size_login_dialog_without_stretching() {
        let hints = SizeHints {
            position: None,
            min_width: Some(380),
            min_height: Some(500),
            max_width: Some(380),
            max_height: Some(500),
        };
        let geom = compute_window_geometry(1280, 800, 380, 500, hints);
        assert_eq!(
            geom,
            TargetGeometry {
                x: 450,
                y: 150,
                width: 380,
                height: 500,
            }
        );
    }

    #[test]
    fn geometry_matches_within_tolerance() {
        let target = TargetGeometry {
            x: 0,
            y: 0,
            width: 3816,
            height: 1744,
        };
        assert!(geometry_matches(0, 0, 3816, 1744, target));
        assert!(!geometry_matches(-133, 117, 3816, 1716, target));
    }

    fn fixed_hints(w: u32, h: u32) -> SizeHints {
        SizeHints {
            position: None,
            min_width: Some(w),
            min_height: Some(h),
            max_width: Some(w),
            max_height: Some(h),
        }
    }

    fn main_window(id: Window) -> WindowCandidate {
        WindowCandidate {
            window: id,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 1000,
            height: 700,
            hints: SizeHints {
                position: None,
                min_width: Some(700),
                min_height: Some(500),
                max_width: None,
                max_height: None,
            },
        }
    }

    #[test]
    fn ignores_fixed_size_menus_and_search_popups_when_main_window_is_open() {
        let main = main_window(10);
        let hamburger_menu = WindowCandidate {
            window: 20,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 180,
            height: 220,
            hints: fixed_hints(180, 220),
        };
        let search_popup = WindowCandidate {
            window: 30,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 360,
            height: 260,
            hints: fixed_hints(360, 260),
        };

        let selected =
            select_window_to_fit(&[main, hamburger_menu, search_popup], Some(10), 1280, 800);
        assert_eq!(
            selected,
            Some(FitSelection {
                window: 10,
                kind: FitTargetKind::Main,
                geometry: TargetGeometry {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 800,
                },
            })
        );
    }

    #[test]
    fn ignores_secondary_resizable_windows_once_main_window_exists() {
        let main = main_window(10);
        let settings_or_viewer = WindowCandidate {
            window: 40,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 640,
            height: 520,
            hints: SizeHints::default(),
        };

        let with_tracked = select_window_to_fit(
            &[main.clone(), settings_or_viewer.clone()],
            Some(10),
            1440,
            900,
        );
        assert_eq!(with_tracked.map(|s| s.window), Some(10));

        let without_tracked = select_window_to_fit(&[main, settings_or_viewer], None, 1440, 900);
        assert_eq!(without_tracked.map(|s| s.window), Some(10));
    }

    #[test]
    fn ignores_narrow_or_short_resizable_popups() {
        let tall_search = WindowCandidate {
            window: 21,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 360,
            height: 520,
            hints: SizeHints::default(),
        };
        let wide_bar = WindowCandidate {
            window: 22,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 600,
            height: 240,
            hints: SizeHints::default(),
        };

        assert_eq!(
            select_window_to_fit(&[tall_search, wide_bar], None, 1280, 800),
            None
        );
    }

    #[test]
    fn centers_standalone_login_dialog_when_no_main_window_exists() {
        let login = WindowCandidate {
            window: 5,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Dialog,
            is_transient: false,
            has_auxiliary_state: false,
            width: 380,
            height: 500,
            hints: fixed_hints(380, 500),
        };
        let small_menu = WindowCandidate {
            window: 6,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 160,
            height: 120,
            hints: fixed_hints(160, 120),
        };

        let selected = select_window_to_fit(&[login, small_menu], None, 1280, 800);
        assert_eq!(
            selected,
            Some(FitSelection {
                window: 5,
                kind: FitTargetKind::LoginDialog,
                geometry: TargetGeometry {
                    x: 450,
                    y: 150,
                    width: 380,
                    height: 500,
                },
            })
        );
    }

    #[test]
    fn ignores_transient_and_auxiliary_fixed_windows_without_main_window() {
        let transient_popup = WindowCandidate {
            window: 7,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: true,
            has_auxiliary_state: false,
            width: 380,
            height: 500,
            hints: fixed_hints(380, 500),
        };
        let skip_taskbar_popup = WindowCandidate {
            window: 8,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: true,
            width: 380,
            height: 500,
            hints: fixed_hints(380, 500),
        };
        let menu_type_popup = WindowCandidate {
            window: 9,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Other,
            is_transient: false,
            has_auxiliary_state: false,
            width: 380,
            height: 500,
            hints: fixed_hints(380, 500),
        };

        assert_eq!(
            select_window_to_fit(
                &[transient_popup, skip_taskbar_popup, menu_type_popup],
                None,
                1280,
                800
            ),
            None
        );
    }

    #[test]
    fn classifies_kde_override_prefix_using_underlying_ewmh_type() {
        const NORMAL: Atom = 1;
        const DIALOG: Atom = 2;
        const UTILITY: Atom = 3;
        const KDE_OVERRIDE: Atom = 4;
        const POPUP_MENU: Atom = 5;

        assert_eq!(
            classify_window_types(
                &[KDE_OVERRIDE, NORMAL],
                NORMAL,
                DIALOG,
                UTILITY,
                KDE_OVERRIDE
            ),
            PrimaryWindowType::Normal
        );
        assert_eq!(
            classify_window_types(
                &[KDE_OVERRIDE, DIALOG, NORMAL],
                NORMAL,
                DIALOG,
                UTILITY,
                KDE_OVERRIDE
            ),
            PrimaryWindowType::Dialog
        );
        assert_eq!(
            classify_window_types(
                &[UTILITY, KDE_OVERRIDE, NORMAL],
                NORMAL,
                DIALOG,
                UTILITY,
                KDE_OVERRIDE
            ),
            PrimaryWindowType::Utility
        );
        assert_eq!(
            classify_window_types(
                &[KDE_OVERRIDE, UTILITY, NORMAL],
                NORMAL,
                DIALOG,
                UTILITY,
                KDE_OVERRIDE
            ),
            PrimaryWindowType::Utility
        );
        assert_eq!(
            classify_window_types(
                &[KDE_OVERRIDE, POPUP_MENU, NORMAL],
                NORMAL,
                DIALOG,
                UTILITY,
                KDE_OVERRIDE
            ),
            PrimaryWindowType::Other
        );
    }

    #[test]
    fn fits_wechat_main_window_at_minimum_height_408_flush_to_origin() {
        let main = WindowCandidate {
            window: 0x1600014,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 946,
            height: 408,
            hints: SizeHints {
                position: None,
                min_width: Some(420),
                min_height: Some(408),
                max_width: Some(1484),
                max_height: Some(678),
            },
        };

        let selected = select_window_to_fit(&[main], None, 1488, 678);
        assert_eq!(
            selected,
            Some(FitSelection {
                window: 0x1600014,
                kind: FitTargetKind::Main,
                geometry: TargetGeometry {
                    x: 0,
                    y: 0,
                    width: 1484,
                    height: 678,
                },
            })
        );
    }

    #[test]
    fn plans_maximize_for_uncapped_main_window_and_bounded_move_when_capped() {
        let wa = WorkArea::from_size(1134, 674);
        let uncapped = FitSelection {
            window: 10,
            kind: FitTargetKind::Main,
            geometry: TargetGeometry {
                x: 0,
                y: 0,
                width: 1134,
                height: 674,
            },
        };
        let none = MaximizedState::default();
        let both = MaximizedState {
            horz: true,
            vert: true,
        };
        let horz_only = MaximizedState {
            horz: true,
            vert: false,
        };
        let vert_only = MaximizedState {
            horz: false,
            vert: true,
        };

        assert_eq!(
            plan_fit_action(uncapped, wa, 0, 0, 1134, 674, none),
            FitAction::Maximize
        );
        assert_eq!(
            plan_fit_action(uncapped, wa, 0, 0, 1134, 674, horz_only),
            FitAction::Maximize
        );
        assert_eq!(
            plan_fit_action(uncapped, wa, 0, 0, 1134, 674, vert_only),
            FitAction::Maximize
        );
        assert_eq!(
            plan_fit_action(uncapped, wa, 0, 0, 1134, 674, both),
            FitAction::None
        );

        let capped_main = WindowCandidate {
            window: 0x1600014,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 1484,
            height: 678,
            hints: SizeHints {
                position: None,
                min_width: Some(420),
                min_height: Some(408),
                max_width: Some(1484),
                max_height: Some(678),
            },
        };
        let wa_above_cap = WorkArea::from_size(1488, 678);
        let selected_above_cap = select_window_to_fit_in_workarea(
            std::slice::from_ref(&capped_main),
            None,
            wa_above_cap,
        )
        .unwrap();
        assert_eq!(
            plan_fit_action(selected_above_cap, wa_above_cap, 0, 0, 1488, 678, both),
            FitAction::ClearMaximizedAndMoveResize(selected_above_cap.geometry)
        );
        assert_eq!(
            plan_fit_action(selected_above_cap, wa_above_cap, 0, 0, 1484, 678, none),
            FitAction::None
        );

        let wa_within_cap = WorkArea::from_size(1280, 678);
        let selected_within_cap = select_window_to_fit_in_workarea(
            std::slice::from_ref(&capped_main),
            None,
            wa_within_cap,
        )
        .unwrap();
        assert_eq!(
            plan_fit_action(selected_within_cap, wa_within_cap, 0, 0, 1280, 678, none),
            FitAction::Maximize
        );

        let one_px_cap = WindowCandidate {
            window: 0x1600015,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 1134,
            height: 674,
            hints: SizeHints {
                position: None,
                min_width: Some(420),
                min_height: Some(408),
                max_width: Some(1133),
                max_height: Some(674),
            },
        };
        let selected_one_px_cap =
            select_window_to_fit_in_workarea(std::slice::from_ref(&one_px_cap), None, wa).unwrap();
        assert_eq!(
            plan_fit_action(selected_one_px_cap, wa, 0, 0, 1134, 674, none),
            FitAction::ClearMaximizedAndMoveResize(TargetGeometry {
                x: 0,
                y: 0,
                width: 1133,
                height: 674,
            })
        );
        assert_eq!(
            plan_fit_action(selected_one_px_cap, wa, 0, 0, 1133, 674, none),
            FitAction::None
        );
    }

    #[test]
    fn plans_unmaximize_and_center_for_login_dialog_including_single_axis_maximized() {
        let wa = WorkArea::from_size(1280, 800);
        let target = TargetGeometry {
            x: 450,
            y: 150,
            width: 380,
            height: 500,
        };
        let selection = FitSelection {
            window: 5,
            kind: FitTargetKind::LoginDialog,
            geometry: target,
        };
        let none = MaximizedState::default();
        let both = MaximizedState {
            horz: true,
            vert: true,
        };
        let horz_only = MaximizedState {
            horz: true,
            vert: false,
        };
        let vert_only = MaximizedState {
            horz: false,
            vert: true,
        };

        assert_eq!(
            plan_fit_action(selection, wa, 450, 150, 380, 500, none),
            FitAction::None
        );
        assert_eq!(
            plan_fit_action(selection, wa, 450, 150, 380, 500, both),
            FitAction::ClearMaximizedAndMoveResize(target)
        );
        assert_eq!(
            plan_fit_action(selection, wa, 450, 150, 380, 500, horz_only),
            FitAction::ClearMaximizedAndMoveResize(target)
        );
        assert_eq!(
            plan_fit_action(selection, wa, 450, 150, 380, 500, vert_only),
            FitAction::ClearMaximizedAndMoveResize(target)
        );
        assert_eq!(
            plan_fit_action(selection, wa, 0, 0, 380, 500, none),
            FitAction::ClearMaximizedAndMoveResize(target)
        );
    }

    #[test]
    fn preserves_nonzero_workarea_origin_for_windows_and_popups() {
        let wa = WorkArea {
            x: 1280,
            y: 40,
            width: 1134,
            height: 674,
        };
        let login = WindowCandidate {
            window: 5,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Dialog,
            is_transient: false,
            has_auxiliary_state: false,
            width: 380,
            height: 500,
            hints: fixed_hints(380, 500),
        };
        let login_sel = select_window_to_fit_in_workarea(&[login], None, wa).unwrap();
        assert_eq!(
            login_sel.geometry,
            TargetGeometry {
                x: 1657,
                y: 127,
                width: 380,
                height: 500,
            }
        );

        let capped_main = WindowCandidate {
            window: 10,
            wm_class: "wechat\0wechat".to_string(),
            primary_type: PrimaryWindowType::Normal,
            is_transient: false,
            has_auxiliary_state: false,
            width: 1000,
            height: 600,
            hints: SizeHints {
                position: None,
                min_width: Some(420),
                min_height: Some(408),
                max_width: Some(1000),
                max_height: Some(600),
            },
        };
        let main_sel = select_window_to_fit_in_workarea(&[capped_main], None, wa).unwrap();
        assert_eq!(
            main_sel.geometry,
            TargetGeometry {
                x: 1280,
                y: 40,
                width: 1000,
                height: 600,
            }
        );

        let popup_hints = SizeHints {
            position: Some((1600, 480)),
            ..SizeHints::default()
        };
        assert_eq!(
            compute_utility_popup_position(1280, 40, 332, 88, popup_hints, wa),
            Some((1600, 480))
        );
        let clamped_hints = SizeHints {
            position: Some((2350, 700)),
            ..SizeHints::default()
        };
        assert_eq!(
            compute_utility_popup_position(1280, 40, 332, 88, clamped_hints, wa),
            Some((2082, 626))
        );
    }

    #[test]
    fn gates_selkies_wm_detection_away_from_openbox_and_unknown_wms() {
        assert!(is_selkies_wm(true, false));
        assert!(!is_selkies_wm(true, true));
        assert!(!is_selkies_wm(false, true));
        assert!(!is_selkies_wm(false, false));
    }

    #[test]
    fn parses_wm_normal_hints_position_and_size_bounds() {
        let vals = [
            (1 << 0) | (1 << 4) | (1 << 5),
            310,
            456,
            332,
            88,
            332,
            88,
            332,
            88,
        ];
        assert_eq!(
            parse_size_hints(&vals),
            SizeHints {
                position: Some((310, 456)),
                min_width: Some(332),
                min_height: Some(88),
                max_width: Some(332),
                max_height: Some(88),
            }
        );

        let no_pos = [1 << 4, 310, 456, 0, 0, 420, 408];
        assert_eq!(
            parse_size_hints(&no_pos),
            SizeHints {
                position: None,
                min_width: Some(420),
                min_height: Some(408),
                max_width: None,
                max_height: None,
            }
        );
    }

    #[test]
    fn repositions_utility_popup_from_origin_to_clamped_hint_position() {
        let wa = WorkArea::from_size(1134, 674);
        let hints = SizeHints {
            position: Some((320, 440)),
            ..SizeHints::default()
        };
        assert_eq!(
            compute_utility_popup_position(0, 0, 332, 88, hints, wa),
            Some((320, 440))
        );

        let offscreen = SizeHints {
            position: Some((1050, 650)),
            ..SizeHints::default()
        };
        assert_eq!(
            compute_utility_popup_position(0, 0, 332, 88, offscreen, wa),
            Some((802, 586))
        );

        assert_eq!(
            compute_utility_popup_position(320, 440, 332, 88, hints, wa),
            None
        );

        let origin_hint = SizeHints {
            position: Some((0, 0)),
            ..SizeHints::default()
        };
        assert_eq!(
            compute_utility_popup_position(0, 0, 332, 88, origin_hint, wa),
            None
        );
    }

    #[test]
    fn popup_tracker_handles_delayed_hints_and_same_xid_remap() {
        let wa = WorkArea::from_size(1134, 674);
        let mut tracker = UtilityPopupTracker::default();
        let popup_xid: Window = 0x1200025;
        let missing_hints = SizeHints::default();
        let first_pos = SizeHints {
            position: Some((320, 440)),
            ..SizeHints::default()
        };
        let second_pos = SizeHints {
            position: Some((410, 460)),
            ..SizeHints::default()
        };

        assert_eq!(
            tracker.evaluate(popup_xid, 0, 0, 332, 88, missing_hints, wa),
            None
        );
        assert!(tracker.has_pending());

        assert_eq!(
            tracker.evaluate(popup_xid, 0, 0, 332, 88, first_pos, wa),
            Some((320, 440))
        );
        assert!(tracker.has_pending());

        assert_eq!(
            tracker.evaluate(popup_xid, 320, 440, 332, 88, first_pos, wa),
            None
        );
        assert!(!tracker.has_pending());

        // Same XID unmapped and remapped between polls: lifecycle event invalidates cache.
        assert!(tracker.invalidate(popup_xid));
        assert_eq!(
            tracker.evaluate(popup_xid, 0, 0, 332, 88, second_pos, wa),
            Some((410, 460))
        );
        assert_eq!(
            tracker.evaluate(popup_xid, 410, 460, 332, 88, second_pos, wa),
            None
        );
        assert!(!tracker.has_pending());
    }

    #[test]
    fn popup_tracker_bounds_rechecks_and_retires_ineligible_or_cleared_entries() {
        let wa = WorkArea::from_size(1134, 674);
        let mut tracker = UtilityPopupTracker::default();
        let popup_xid: Window = 0x1200099;
        let missing_hints = SizeHints::default();

        for _ in 0..MAX_POPUP_ORIGIN_RECHECKS {
            assert_eq!(
                tracker.evaluate(popup_xid, 0, 0, 200, 80, missing_hints, wa),
                None
            );
        }
        assert!(!tracker.has_pending());

        let reclassified_xid: Window = 0x12000aa;
        assert_eq!(
            tracker.evaluate(reclassified_xid, 0, 0, 200, 80, missing_hints, wa),
            None
        );
        assert!(tracker.has_pending());
        tracker.retain_present(&[]);
        assert!(!tracker.has_pending());

        assert_eq!(
            tracker.evaluate(reclassified_xid, 0, 0, 200, 80, missing_hints, wa),
            None
        );
        assert!(tracker.has_pending());
        tracker.clear();
        assert!(!tracker.has_pending());
    }

    #[test]
    fn retained_reaper_policy_respects_threshold_and_backoff() {
        let mut reaper = RetainedClientReaper::default();
        let t0 = Instant::now();

        assert!(reaper.due_for_check(t0, true));
        reaper.record_check(t0);
        assert!(!reaper.due_for_check(t0 + Duration::from_secs(5), true));
        assert!(reaper.due_for_check(t0 + RETAINED_REAP_CHECK_INTERVAL, true));

        assert!(!reaper.should_reap(t0, Some(RETAINED_REAP_THRESHOLD - 1)));
        assert!(reaper.should_reap(t0, Some(RETAINED_REAP_THRESHOLD)));

        reaper.record_reap(t0, 0);
        assert!(!reaper.should_reap(
            t0 + RETAINED_REAP_CHECK_INTERVAL,
            Some(RETAINED_REAP_THRESHOLD)
        ));
        assert!(reaper.should_reap(
            t0 + RETAINED_REAP_NOOP_COOLDOWN,
            Some(RETAINED_REAP_THRESHOLD)
        ));

        let t1 = t0 + RETAINED_REAP_NOOP_COOLDOWN;
        reaper.record_reap(t1, 12);
        assert!(reaper.should_reap(
            t1 + RETAINED_REAP_CHECK_INTERVAL,
            Some(RETAINED_REAP_THRESHOLD)
        ));
    }

    #[test]
    fn retained_reaper_falls_back_conservatively_without_xres() {
        let mut reaper = RetainedClientReaper::default();
        let t0 = Instant::now();

        assert!(reaper.due_for_check(t0, false));
        assert!(reaper.should_reap(t0, None));
        reaper.record_check(t0);
        reaper.record_reap(t0, 0);

        assert!(!reaper.due_for_check(t0 + Duration::from_secs(60), false));
        assert!(!reaper.should_reap(t0 + Duration::from_secs(60), None));
        assert!(reaper.due_for_check(t0 + RETAINED_REAP_FALLBACK_INTERVAL, false));
        assert!(reaper.should_reap(t0 + RETAINED_REAP_FALLBACK_INTERVAL, None));
    }

    #[test]
    fn probe_reports_x11_max_clients_setup_failure() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use x11rb::reexports::x11rb_protocol::parse_display::ConnectAddress;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-probe-maxclients-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xtest");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut prefix = [0u8; 12];
            let _ = stream.read_exact(&mut prefix);
            let reason = b"Maximum number of clients reached";
            let pad = (4 - (reason.len() % 4)) % 4;
            let words = ((reason.len() + pad) / 4) as u16;
            let mut reply = Vec::with_capacity(8 + reason.len() + pad);
            reply.push(0);
            reply.push(reason.len() as u8);
            reply.extend_from_slice(&11u16.to_ne_bytes());
            reply.extend_from_slice(&0u16.to_ne_bytes());
            reply.extend_from_slice(&words.to_ne_bytes());
            reply.extend_from_slice(reason);
            reply.resize(8 + reason.len() + pad, 0);
            let _ = stream.write_all(&reply);
        });

        let (stream, _) = DefaultStream::connect(&ConnectAddress::Socket(
            sock_path.to_string_lossy().into_owned(),
        ))
        .unwrap();
        let err = probe_stream_with_deadline(
            stream,
            0,
            Vec::new(),
            Vec::new(),
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap_err();
        let _ = server.join();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            err.contains("Maximum number of clients reached"),
            "unexpected probe error: {err}"
        );
    }

    #[test]
    fn probe_times_out_when_x11_server_hangs_after_accept() {
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use x11rb::reexports::x11rb_protocol::parse_display::ConnectAddress;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-probe-hang-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xhang");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let started = Instant::now();
        let (stream, _) = DefaultStream::connect(&ConnectAddress::Socket(
            sock_path.to_string_lossy().into_owned(),
        ))
        .unwrap();
        let err = probe_stream_with_deadline(
            stream,
            0,
            Vec::new(),
            Vec::new(),
            Instant::now() + Duration::from_millis(150),
        )
        .unwrap_err();
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        let _ = server.join();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            elapsed < Duration::from_secs(1),
            "probe exceeded timeout budget: {elapsed:?}"
        );
        assert!(
            err.to_ascii_lowercase().contains("timed out"),
            "expected timeout error, got: {err}"
        );
    }
}
