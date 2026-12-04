use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::io::{self, IoSlice};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ParseError;
use x11rb::protocol::randr::{self, ConnectionExt as _, NotifyMask};
use x11rb::protocol::res::ConnectionExt as _;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    Kill, Window,
};
use x11rb::protocol::Event;
use x11rb::reexports::x11rb_protocol::parse_display::{self, ConnectAddress};
use x11rb::reexports::x11rb_protocol::xauth;
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;
use x11rb::x11_utils::TryParse;

use crate::health::SharedState;

const MIN_MAIN_WIDTH: u16 = 400;
const MIN_MAIN_HEIGHT: u16 = 380;
const MIN_LOGIN_WIDTH: u32 = 200;
const MIN_LOGIN_HEIGHT: u32 = 200;
const GEOMETRY_TOLERANCE_PX: i32 = 2;
const MAX_POPUP_ORIGIN_RECHECKS: u8 = 4;
const RETAINED_REAP_THRESHOLD: u32 = 48;
const RETAINED_REAP_MIN_EMPTY_CLIENTS: u32 = 16;
const RETAINED_REAP_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const RETAINED_REAP_NOOP_COOLDOWN: Duration = Duration::from_secs(60);
const WATCHER_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const WATCHER_IO_TIMEOUT: Duration = Duration::from_secs(2);
const FIT_ONCE_IO_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(100);
const UNIX_CONNECT_RETRY_SLICE: Duration = Duration::from_millis(20);

const SELKIES_XVFB_BIN_PATH: &str = "/usr/local/libexec/selkies/Xvfb";

struct SingleFlightSlot {
    busy: Mutex<bool>,
    cv: Condvar,
}

impl SingleFlightSlot {
    const fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn try_acquire_until(
        &'static self,
        deadline: Instant,
        shutdown: Option<&AtomicBool>,
        timeout_msg: &'static str,
    ) -> io::Result<SingleFlightGuard> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy {
            if shutdown_requested(shutdown) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "X11 shutdown requested",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, timeout_msg));
            }
            let slice = if shutdown.is_some() {
                remaining.min(SHUTDOWN_POLL_SLICE)
            } else {
                remaining
            };
            let (guard, _) = self
                .cv
                .wait_timeout(busy, slice)
                .unwrap_or_else(|e| e.into_inner());
            busy = guard;
        }
        *busy = true;
        Ok(SingleFlightGuard(self))
    }
}

struct SingleFlightGuard(&'static SingleFlightSlot);

impl Drop for SingleFlightGuard {
    fn drop(&mut self) {
        let mut busy = self.0.busy.lock().unwrap_or_else(|e| e.into_inner());
        *busy = false;
        self.0.cv.notify_all();
    }
}

static DNS_LOOKUP_SLOT: SingleFlightSlot = SingleFlightSlot::new();
static XAUTH_LOOKUP_SLOT: SingleFlightSlot = SingleFlightSlot::new();
#[cfg(test)]
static XAUTH_WORKER_SPAWNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

type X11Conn = RustConnection<BoundedStream>;
type PeerAddr = (xauth::Family, Vec<u8>);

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

struct BoundedStream {
    inner: DefaultStream,
    deadline: Option<Instant>,
    use_fixed_deadline: AtomicBool,
    io_timeout: Duration,
    shutdown: Option<Arc<AtomicBool>>,
}

impl BoundedStream {
    fn clear_fixed_deadline(&self) {
        self.use_fixed_deadline.store(false, Ordering::Relaxed);
    }

    fn raw_fd(&self) -> libc::c_int {
        self.inner.as_raw_fd()
    }
}

fn shutdown_requested(shutdown: Option<&AtomicBool>) -> bool {
    shutdown.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn poll_fd_bounded(
    fd: libc::c_int,
    events: libc::c_short,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<()> {
    loop {
        if shutdown_requested(shutdown) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "X11 shutdown requested",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 operation timed out",
            ));
        }
        let slice = if shutdown.is_some() {
            remaining.min(SHUTDOWN_POLL_SLICE)
        } else {
            remaining
        };
        let timeout_ms = slice.as_millis().max(1).min(libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            return Ok(());
        }
        if rc == 0 {
            continue;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn check_socket_error(fd: libc::c_int) -> io::Result<()> {
    let mut sock_err: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut sock_err as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if sock_err != 0 {
        return Err(io::Error::from_raw_os_error(sock_err));
    }
    Ok(())
}

fn connect_unix_bounded(
    path: &str,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(DefaultStream, PeerAddr)> {
    let bytes = path.as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Unix socket path",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    loop {
        if shutdown_requested(shutdown) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "X11 shutdown requested",
            ));
        }
        let rc = unsafe {
            libc::connect(
                owned_fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast(),
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINPROGRESS) => {
                poll_fd_bounded(owned_fd.as_raw_fd(), libc::POLLOUT, deadline, shutdown)?;
                check_socket_error(owned_fd.as_raw_fd())?;
                break;
            }
            // On Linux, a non-blocking AF_UNIX connect returns EAGAIN when the server's accept queue is full.
            Some(libc::EAGAIN) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "X11 socket connect timed out",
                    ));
                }
                std::thread::sleep(remaining.min(UNIX_CONNECT_RETRY_SLICE));
            }
            Some(libc::EINTR) => continue,
            _ => return Err(err),
        }
    }

    let unix_stream = UnixStream::from(owned_fd);
    DefaultStream::from_unix_stream(unix_stream)
}

fn resolve_tcp_addrs_bounded(
    host: &str,
    port: u16,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]);
    }
    let slot_guard = DNS_LOOKUP_SLOT.try_acquire_until(
        deadline,
        shutdown,
        "X11 DNS lookup timed out (previous lookup still pending)",
    )?;
    let host_owned = host.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("x11-dns".to_string())
        .spawn(move || {
            let _slot = slot_guard;
            let res = (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        })?;
    loop {
        if shutdown_requested(shutdown) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "X11 shutdown requested",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 DNS lookup timed out",
            ));
        }
        let slice = if shutdown.is_some() {
            remaining.min(SHUTDOWN_POLL_SLICE)
        } else {
            remaining
        };
        match rx.recv_timeout(slice) {
            Ok(res) => return res,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("X11 DNS lookup terminated unexpectedly"))
            }
        }
    }
}

fn connect_tcp_bounded(
    host: &str,
    port: u16,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(DefaultStream, PeerAddr)> {
    let addrs = resolve_tcp_addrs_bounded(host, port, deadline, shutdown)?;
    let mut last_err = None;
    for sock_addr in addrs {
        if shutdown_requested(shutdown) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "X11 shutdown requested",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 TCP connect timed out",
            ));
        }
        match TcpStream::connect_timeout(&sock_addr, remaining) {
            Ok(stream) => return DefaultStream::from_tcp_stream(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no TCP address resolved")
    }))
}

fn get_auth_bounded(
    family: xauth::Family,
    address: Vec<u8>,
    display: u16,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let slot_guard = XAUTH_LOOKUP_SLOT.try_acquire_until(
        deadline,
        shutdown,
        "X11 authority lookup timed out (previous lookup still pending)",
    )?;
    #[cfg(test)]
    XAUTH_WORKER_SPAWNS.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("x11-xauth".to_string())
        .spawn(move || {
            let _slot = slot_guard;
            let auth = xauth::get_auth(family, &address, display)
                .unwrap_or(None)
                .unwrap_or_default();
            let _ = tx.send(auth);
        })?;
    loop {
        if shutdown_requested(shutdown) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "X11 shutdown requested",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "X11 authority lookup timed out",
            ));
        }
        let slice = if shutdown.is_some() {
            remaining.min(SHUTDOWN_POLL_SLICE)
        } else {
            remaining
        };
        match rx.recv_timeout(slice) {
            Ok(auth) => return Ok(auth),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other(
                    "X11 authority lookup terminated unexpectedly",
                ))
            }
        }
    }
}

fn connect_address_bounded(
    addr: &ConnectAddress<'_>,
    deadline: Instant,
    shutdown: Option<&AtomicBool>,
) -> io::Result<(DefaultStream, PeerAddr)> {
    match addr {
        ConnectAddress::Socket(path) => connect_unix_bounded(path, deadline, shutdown),
        ConnectAddress::Hostname(host, port) => {
            connect_tcp_bounded(host, *port, deadline, shutdown)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported X11 address family",
        )),
    }
}

impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let mut events: libc::c_short = 0;
        if mode.readable() {
            events |= libc::POLLIN;
        }
        if mode.writable() {
            events |= libc::POLLOUT;
        }
        let deadline = if self.use_fixed_deadline.load(Ordering::Relaxed) {
            self.deadline
                .unwrap_or_else(|| Instant::now() + self.io_timeout)
        } else {
            Instant::now() + self.io_timeout
        };
        poll_fd_bounded(
            self.inner.as_raw_fd(),
            events,
            deadline,
            self.shutdown.as_deref(),
        )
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

fn connect_display_bounded(
    display: Option<&str>,
    connect_timeout: Duration,
    io_timeout: Duration,
    fixed_deadline: bool,
    shutdown: Option<Arc<AtomicBool>>,
) -> std::result::Result<(X11Conn, usize, bool), String> {
    let deadline = Instant::now() + connect_timeout;
    let parsed =
        parse_display::parse_display(display).map_err(|e| format!("invalid DISPLAY: {e}"))?;
    let screen_index = parsed.screen as usize;
    let addresses: Vec<ConnectAddress<'_>> =
        if parsed.protocol.as_deref() == Some("unix") && parsed.host.starts_with('/') {
            vec![ConnectAddress::Socket(parsed.host.clone())]
        } else {
            parsed.connect_instruction().collect()
        };
    let mut last_err = None;
    for addr in addresses {
        let is_local_unix = matches!(addr, ConnectAddress::Socket(_));
        match connect_address_bounded(&addr, deadline, shutdown.as_deref()) {
            Ok((stream, (family, address))) => {
                let (auth_name, auth_data) = get_auth_bounded(
                    family,
                    address,
                    parsed.display,
                    deadline,
                    shutdown.as_deref(),
                )
                .map_err(|e| format!("X11 auth lookup failed: {e}"))?;
                let bounded = BoundedStream {
                    inner: stream,
                    deadline: Some(deadline),
                    use_fixed_deadline: AtomicBool::new(true),
                    io_timeout,
                    shutdown: shutdown.clone(),
                };
                let conn = RustConnection::connect_to_stream_with_auth_info(
                    bounded,
                    screen_index,
                    auth_name,
                    auth_data,
                )
                .map_err(|e| format!("X11 connect failed: {e}"))?;
                if !fixed_deadline {
                    conn.stream().clear_fixed_deadline();
                }
                return Ok((conn, screen_index, is_local_unix));
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::Interrupted
                    && shutdown_requested(shutdown.as_deref())
                {
                    return Err("X11 connect cancelled by shutdown".to_string());
                }
                last_err = Some(err.to_string());
            }
        }
    }
    Err(format!(
        "X11 socket connect failed: {}",
        last_err.unwrap_or_else(|| "no address to connect to".to_string())
    ))
}

fn probe_conn_roundtrip(conn: &X11Conn) -> std::result::Result<(), String> {
    conn.get_input_focus()
        .map_err(|e| format!("X11 round-trip failed: {e}"))?
        .reply()
        .map_err(|e| format!("X11 reply failed: {e}"))?;
    Ok(())
}

pub fn probe_new_client_for_display(
    display: Option<&str>,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let (conn, _screen_num, _is_local_unix) =
        connect_display_bounded(display, timeout, timeout, true, None)?;
    probe_conn_roundtrip(&conn)
}

pub fn probe_new_client(timeout: Duration) -> std::result::Result<(), String> {
    probe_new_client_for_display(None, timeout)
}

fn is_wayland_session_env(wayland_display: Option<&str>, session_type: Option<&str>) -> bool {
    wayland_display.is_some_and(|v| !v.trim().is_empty())
        || session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
}

fn is_wayland_session() -> bool {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    is_wayland_session_env(wayland_display.as_deref(), session_type.as_deref())
}

#[derive(Debug, Default)]
struct RetainedClientReaper {
    last_check: Option<Instant>,
    last_reap: Option<Instant>,
    noop_backoff: bool,
}

impl RetainedClientReaper {
    fn due_for_check(&self, now: Instant, eligible: bool) -> bool {
        if !eligible {
            return false;
        }
        self.last_check
            .is_none_or(|t| now.saturating_duration_since(t) >= RETAINED_REAP_CHECK_INTERVAL)
    }

    fn should_reap(&self, now: Instant, total_clients: u32, empty_clients: u32) -> bool {
        if total_clients < RETAINED_REAP_THRESHOLD
            || empty_clients < RETAINED_REAP_MIN_EMPTY_CLIENTS
        {
            return false;
        }
        let cooldown = if self.noop_backoff {
            RETAINED_REAP_NOOP_COOLDOWN
        } else {
            RETAINED_REAP_CHECK_INTERVAL
        };
        self.last_reap
            .is_none_or(|t| now.saturating_duration_since(t) >= cooldown)
    }

    fn record_check(&mut self, now: Instant) {
        self.last_check = Some(now);
    }

    fn record_reap(&mut self, now: Instant, freed: u32) {
        self.last_reap = Some(now);
        self.noop_backoff = freed == 0;
    }
}

#[derive(Debug, Clone)]
struct ActiveCrtcSnapshot {
    crtc: u32,
    x: i16,
    y: i16,
    rotation: randr::Rotation,
    outputs: Vec<u32>,
    mode_info: randr::ModeInfo,
    mode_name: Vec<u8>,
}

#[derive(Debug, Clone)]
struct RandrLayoutSnapshot {
    screen_w: u16,
    screen_h: u16,
    mm_w: u32,
    mm_h: u32,
    crtcs: Vec<ActiveCrtcSnapshot>,
}

fn extract_mode_names(
    modes: &[randr::ModeInfo],
    names: &[u8],
) -> HashMap<u32, (randr::ModeInfo, Vec<u8>)> {
    let mut map = HashMap::with_capacity(modes.len());
    let mut offset = 0usize;
    for &info in modes {
        let len = usize::from(info.name_len);
        let Some(end) = offset.checked_add(len) else {
            break;
        };
        let Some(name_slice) = names.get(offset..end) else {
            break;
        };
        offset = end;
        map.insert(info.id, (info, name_slice.to_vec()));
    }
    map
}

struct RawReplyBytes(Vec<u8>);

impl TryParse for RawReplyBytes {
    fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
        Ok((Self(value.to_vec()), &[]))
    }
}

// Parse RRGetScreenInfo reply bytes directly because x11rb's generated parser
// fails when a server lists multiple refresh rates for a screen size. Only accept
// physical dimensions whose entry matches the whole-screen pixel geometry so a
// per-output size on a multi-monitor desktop is never mistaken for whole-screen DPI.
fn parse_randr_screen_info_mm(
    reply: &[u8],
    expected_w: u16,
    expected_h: u16,
) -> Option<(u32, u32)> {
    let read_u16 = |offset: usize| -> Option<u16> {
        Some(u16::from_ne_bytes([
            *reply.get(offset)?,
            *reply.get(offset + 1)?,
        ]))
    };
    let n_sizes = read_u16(20)?;
    let size_id = read_u16(22)?;
    if size_id >= n_sizes {
        return None;
    }
    let entry_offset = 32usize.checked_add(usize::from(size_id).checked_mul(8)?)?;
    let entry_w = read_u16(entry_offset)?;
    let entry_h = read_u16(entry_offset + 2)?;
    if entry_w != expected_w || entry_h != expected_h {
        return None;
    }
    let mm_w = u32::from(read_u16(entry_offset + 4)?);
    let mm_h = u32::from(read_u16(entry_offset + 6)?);
    if mm_w == 0 || mm_h == 0 {
        return None;
    }
    Some((mm_w, mm_h))
}

fn query_randr_screen_mm(
    conn: &X11Conn,
    root: Window,
    expected_w: u16,
    expected_h: u16,
) -> Option<(u32, u32)> {
    let ext = conn
        .extension_information(randr::X11_EXTENSION_NAME)
        .ok()
        .flatten()?;
    let mut req = [0u8; 8];
    req[0] = ext.major_opcode;
    req[1] = 5;
    req[2..4].copy_from_slice(&2u16.to_ne_bytes());
    req[4..8].copy_from_slice(&root.to_ne_bytes());
    let raw = conn
        .send_request_with_reply::<RawReplyBytes>(&[IoSlice::new(&req)], Vec::new())
        .ok()?
        .reply()
        .ok()?;
    parse_randr_screen_info_mm(&raw.0, expected_w, expected_h)
}

fn snapshot_randr_layout(conn: &X11Conn, root: Window) -> Option<RandrLayoutSnapshot> {
    let geom = conn.get_geometry(root).ok()?.reply().ok()?;
    let (mm_w, mm_h) = query_randr_screen_mm(conn, root, geom.width, geom.height)?;
    let res = conn.randr_get_screen_resources(root).ok()?.reply().ok()?;
    let mode_map = extract_mode_names(&res.modes, &res.names);
    let mut crtcs = Vec::new();
    for crtc in res.crtcs {
        let ci = conn
            .randr_get_crtc_info(crtc, res.config_timestamp)
            .ok()?
            .reply()
            .ok()?;
        if ci.mode == 0 || ci.outputs.is_empty() {
            continue;
        }
        let (mode_info, mode_name) = mode_map.get(&ci.mode)?;
        crtcs.push(ActiveCrtcSnapshot {
            crtc,
            x: ci.x,
            y: ci.y,
            rotation: ci.rotation,
            outputs: ci.outputs,
            mode_info: *mode_info,
            mode_name: mode_name.clone(),
        });
    }
    Some(RandrLayoutSnapshot {
        screen_w: geom.width,
        screen_h: geom.height,
        mm_w,
        mm_h,
        crtcs,
    })
}

fn mode_timings_match(
    a: &randr::ModeInfo,
    a_name: &[u8],
    b: &randr::ModeInfo,
    b_name: &[u8],
) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.dot_clock == b.dot_clock
        && a.hsync_start == b.hsync_start
        && a.hsync_end == b.hsync_end
        && a.htotal == b.htotal
        && a.hskew == b.hskew
        && a.vsync_start == b.vsync_start
        && a.vsync_end == b.vsync_end
        && a.vtotal == b.vtotal
        && a.mode_flags == b.mode_flags
        && a_name == b_name
}

fn crtc_snapshot_matches(a: &ActiveCrtcSnapshot, b: &ActiveCrtcSnapshot) -> bool {
    a.crtc == b.crtc
        && a.x == b.x
        && a.y == b.y
        && a.rotation == b.rotation
        && a.outputs == b.outputs
        && mode_timings_match(&a.mode_info, &a.mode_name, &b.mode_info, &b.mode_name)
}

fn randr_layouts_match(before: &RandrLayoutSnapshot, after: &RandrLayoutSnapshot) -> bool {
    if before.screen_w != after.screen_w
        || before.screen_h != after.screen_h
        || before.mm_w != after.mm_w
        || before.mm_h != after.mm_h
        || before.crtcs.len() != after.crtcs.len()
    {
        return false;
    }
    before.crtcs.iter().all(|prev| {
        after
            .crtcs
            .iter()
            .any(|cur| crtc_snapshot_matches(prev, cur))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RandrRestoreSteps {
    grow_screen: Option<(u16, u16)>,
    crtcs_to_disable: Vec<u32>,
    crtcs_to_apply: Vec<u32>,
    final_screen: Option<(u16, u16)>,
}

fn plan_randr_restore_steps(
    before: &RandrLayoutSnapshot,
    after: &RandrLayoutSnapshot,
) -> RandrRestoreSteps {
    if randr_layouts_match(before, after) {
        return RandrRestoreSteps {
            grow_screen: None,
            crtcs_to_disable: Vec::new(),
            crtcs_to_apply: Vec::new(),
            final_screen: None,
        };
    }

    let inter_w = before.screen_w.max(after.screen_w);
    let inter_h = before.screen_h.max(after.screen_h);
    let grow_screen = if inter_w > after.screen_w || inter_h > after.screen_h {
        Some((inter_w, inter_h))
    } else {
        None
    };

    let crtcs_to_disable: Vec<u32> = after
        .crtcs
        .iter()
        .filter(|cur| !before.crtcs.iter().any(|prev| prev.crtc == cur.crtc))
        .map(|cur| cur.crtc)
        .collect();

    let screen_changed = before.screen_w != after.screen_w
        || before.screen_h != after.screen_h
        || before.mm_w != after.mm_w
        || before.mm_h != after.mm_h;
    let mut crtcs_to_apply = Vec::new();
    for prev in &before.crtcs {
        let preserved = after
            .crtcs
            .iter()
            .any(|cur| crtc_snapshot_matches(prev, cur));
        if !preserved || screen_changed {
            crtcs_to_apply.push(prev.crtc);
        }
    }

    let need_final_screen = before.screen_w < inter_w
        || before.screen_h < inter_h
        || (grow_screen.is_none() && (before.mm_w != after.mm_w || before.mm_h != after.mm_h));
    let final_screen = need_final_screen.then_some((before.screen_w, before.screen_h));

    RandrRestoreSteps {
        grow_screen,
        crtcs_to_disable,
        crtcs_to_apply,
        final_screen,
    }
}

fn scaled_mm(px: u16, ref_px: u16, ref_mm: u32) -> u32 {
    if ref_px == 0 {
        return ref_mm.max(1);
    }
    ((u64::from(px) * u64::from(ref_mm.max(1))) / u64::from(ref_px)).max(1) as u32
}

fn apply_randr_restore(
    conn: &X11Conn,
    root: Window,
    before: &RandrLayoutSnapshot,
    after: &RandrLayoutSnapshot,
) -> std::result::Result<bool, String> {
    if randr_layouts_match(before, after) {
        return Ok(false);
    }
    let steps = plan_randr_restore_steps(before, after);
    if steps.grow_screen.is_none()
        && steps.crtcs_to_disable.is_empty()
        && steps.crtcs_to_apply.is_empty()
        && steps.final_screen.is_none()
    {
        return Err("RandR layouts differed but no restore steps were planned".to_string());
    }

    let res = conn
        .randr_get_screen_resources(root)
        .map_err(|e| format!("GetScreenResources: {e}"))?
        .reply()
        .map_err(|e| format!("GetScreenResources reply: {e}"))?;
    let existing = extract_mode_names(&res.modes, &res.names);

    let mut modes_to_apply: Vec<(&ActiveCrtcSnapshot, u32)> =
        Vec::with_capacity(steps.crtcs_to_apply.len());
    for crtc_id in &steps.crtcs_to_apply {
        let Some(crtc) = before.crtcs.iter().find(|c| c.crtc == *crtc_id) else {
            continue;
        };
        let mode_id = match existing.iter().find(|(_, (info, name))| {
            mode_timings_match(info, name, &crtc.mode_info, &crtc.mode_name)
        }) {
            Some((&id, _)) => id,
            None => {
                let mut info = crtc.mode_info;
                info.id = 0;
                conn.randr_create_mode(root, info, &crtc.mode_name)
                    .map_err(|e| format!("CreateMode: {e}"))?
                    .reply()
                    .map_err(|e| format!("CreateMode reply: {e}"))?
                    .mode
            }
        };
        for &output in &crtc.outputs {
            let _ = conn
                .randr_add_output_mode(output, mode_id)
                .map_err(|e| format!("AddOutputMode: {e}"))?
                .check();
        }
        modes_to_apply.push((crtc, mode_id));
    }

    for crtc_id in &steps.crtcs_to_disable {
        let reply = conn
            .randr_set_crtc_config(
                *crtc_id,
                x11rb::CURRENT_TIME,
                res.config_timestamp,
                0,
                0,
                0,
                randr::Rotation::ROTATE0,
                &[],
            )
            .map_err(|e| format!("SetCrtcConfig disable: {e}"))?
            .reply()
            .map_err(|e| format!("SetCrtcConfig disable reply: {e}"))?;
        if reply.status != randr::SetConfig::SUCCESS {
            return Err(format!(
                "SetCrtcConfig disable failed for CRTC {crtc_id} with {:?}",
                reply.status
            ));
        }
    }

    if let Some((grow_w, grow_h)) = steps.grow_screen {
        let mm_w = scaled_mm(grow_w, before.screen_w, before.mm_w);
        let mm_h = scaled_mm(grow_h, before.screen_h, before.mm_h);
        conn.randr_set_screen_size(root, grow_w, grow_h, mm_w, mm_h)
            .map_err(|e| format!("SetScreenSize grow: {e}"))?
            .check()
            .map_err(|e| format!("SetScreenSize grow reply: {e}"))?;
    }

    for (crtc, mode_id) in modes_to_apply {
        let reply = conn
            .randr_set_crtc_config(
                crtc.crtc,
                x11rb::CURRENT_TIME,
                res.config_timestamp,
                crtc.x,
                crtc.y,
                mode_id,
                crtc.rotation,
                &crtc.outputs,
            )
            .map_err(|e| format!("SetCrtcConfig: {e}"))?
            .reply()
            .map_err(|e| format!("SetCrtcConfig reply: {e}"))?;
        if reply.status != randr::SetConfig::SUCCESS {
            return Err(format!(
                "SetCrtcConfig failed for CRTC {} with {:?}",
                crtc.crtc, reply.status
            ));
        }
    }

    if let Some((final_w, final_h)) = steps.final_screen {
        conn.randr_set_screen_size(root, final_w, final_h, before.mm_w, before.mm_h)
            .map_err(|e| format!("SetScreenSize final: {e}"))?
            .check()
            .map_err(|e| format!("SetScreenSize final reply: {e}"))?;
    }

    conn.flush().map_err(|e| format!("flush: {e}"))?;
    let verified = snapshot_randr_layout(conn, root)
        .ok_or_else(|| "post-restore snapshot failed".to_string())?;
    if !randr_layouts_match(before, &verified) {
        return Err(format!(
            "verified layout {}x{} ({}x{}mm) did not match expected {}x{} ({}x{}mm)",
            verified.screen_w,
            verified.screen_h,
            verified.mm_w,
            verified.mm_h,
            before.screen_w,
            before.screen_h,
            before.mm_w,
            before.mm_h
        ));
    }
    Ok(true)
}

struct ServerGrabGuard<'a> {
    conn: &'a X11Conn,
    released: bool,
}

impl<'a> ServerGrabGuard<'a> {
    fn acquire(conn: &'a X11Conn) -> Result<Self> {
        let cookie = conn.grab_server()?;
        let guard = Self {
            conn,
            released: false,
        };
        cookie.check()?;
        Ok(guard)
    }

    fn release(mut self) -> Result<()> {
        self.released = true;
        self.conn.ungrab_server()?.check()?;
        Ok(())
    }
}

impl Drop for ServerGrabGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.conn.ungrab_server();
            let _ = self.conn.flush();
        }
    }
}

fn is_container_xvfb_peer(
    peer_pid: libc::pid_t,
    peer_uid: libc::uid_t,
    self_uid: libc::uid_t,
    peer_exe: Option<&std::path::Path>,
) -> bool {
    peer_pid > 0
        && peer_uid == self_uid
        && peer_exe == Some(std::path::Path::new(SELKIES_XVFB_BIN_PATH))
}

fn verify_container_xvfb_peer(conn: &X11Conn) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            conn.stream().raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 || len as usize != std::mem::size_of::<libc::ucred>() {
        return false;
    }
    let self_uid = unsafe { libc::geteuid() };
    let peer_exe = (cred.pid > 0)
        .then(|| std::fs::read_link(format!("/proc/{}/exe", cred.pid)).ok())
        .flatten();
    is_container_xvfb_peer(cred.pid, cred.uid, self_uid, peer_exe.as_deref())
}

pub struct WatcherHandle {
    done_rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    pub fn join_timeout(mut self, grace: Duration) {
        match self.done_rx.recv_timeout(grace) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(handle) = self.join.take() {
                    let _ = handle.join();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

pub fn spawn_watcher(
    state: Arc<SharedState>,
    window_autofit: bool,
    _show_tray: bool,
) -> Result<WatcherHandle> {
    let (done_tx, done_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("x11-autofit".to_string())
        .spawn(move || {
            watcher_loop(state, window_autofit);
            let _ = done_tx.send(());
        })?;
    Ok(WatcherHandle {
        done_rx,
        join: Some(handle),
    })
}

pub fn fit_once(_show_tray: bool) -> Result<()> {
    let (conn, screen_num, _) =
        connect_display_bounded(None, FIT_ONCE_IO_TIMEOUT, FIT_ONCE_IO_TIMEOUT, false, None)
            .map_err(anyhow::Error::msg)?;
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

fn sleep_until_shutdown(duration: Duration, shutdown: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !shutdown.load(Ordering::Relaxed) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(SHUTDOWN_POLL_SLICE));
    }
}

fn watcher_loop(state: Arc<SharedState>, window_autofit: bool) {
    while !state.shutdown.load(Ordering::Relaxed) {
        match connect_display_bounded(
            None,
            WATCHER_CONNECT_TIMEOUT,
            WATCHER_IO_TIMEOUT,
            false,
            Some(Arc::clone(&state.shutdown)),
        ) {
            Ok((conn, screen_num, is_local_unix)) => {
                if let Err(err) =
                    run_connected_loop(&conn, screen_num, is_local_unix, &state, window_autofit)
                {
                    if !state.shutdown.load(Ordering::Relaxed) {
                        eprintln!("[wechat-x11] Disconnected from X11: {err}");
                    }
                }
                state.set_display_state(false, None);
            }
            Err(_) => {
                state.set_display_state(false, None);
            }
        }
        sleep_until_shutdown(Duration::from_secs(1), &state.shutdown);
    }
}

fn query_x11_clients(conn: &X11Conn) -> Option<Vec<u32>> {
    let reply = conn.res_query_clients().ok()?.reply().ok()?;
    Some(reply.clients.into_iter().map(|c| c.resource_base).collect())
}

fn count_zero_resource_clients(conn: &X11Conn, client_bases: &[u32]) -> u32 {
    let mut empty = 0u32;
    for &base in client_bases {
        if base == 0 {
            continue;
        }
        if let Some(reply) = conn
            .res_query_client_resources(base)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            if reply.types.is_empty() {
                empty = empty.saturating_add(1);
            }
        }
    }
    empty
}

fn maybe_reap_retained_clients(
    conn: &X11Conn,
    root: Window,
    state: &SharedState,
    reap_eligible: bool,
    reaper: &mut RetainedClientReaper,
) -> Result<()> {
    let now = Instant::now();
    if !reaper.due_for_check(now, reap_eligible) {
        return Ok(());
    }
    reaper.record_check(now);

    let Some(clients) = query_x11_clients(conn) else {
        state.set_x11_clients(None);
        return Ok(());
    };
    let before_count = u32::try_from(clients.len()).unwrap_or(u32::MAX);
    state.set_x11_clients(Some(before_count));

    if before_count < RETAINED_REAP_THRESHOLD {
        return Ok(());
    }

    let empty_clients = count_zero_resource_clients(conn, &clients);
    if !reaper.should_reap(now, before_count, empty_clients) {
        return Ok(());
    }

    let grab = ServerGrabGuard::acquire(conn)?;
    let Some(before_layout) = snapshot_randr_layout(conn, root) else {
        grab.release()?;
        reaper.record_reap(now, 0);
        return Ok(());
    };

    // Selkies's seat_desktop_windows_blocking opens short-lived X11 connections with
    // RetainTemporary close-down mode, leaking zero-resource Xvfb client slots after socket close;
    // KillClient(AllTemporary) reaps only already-disconnected RetainTemporary clients.
    let reaped = conn
        .kill_client(Kill::ALL_TEMPORARY)
        .ok()
        .and_then(|cookie| cookie.check().ok())
        .is_some();
    if !reaped {
        grab.release()?;
        reaper.record_reap(now, 0);
        return Ok(());
    }

    let after_layout = snapshot_randr_layout(conn, root);
    let restore_outcome = match after_layout.as_ref() {
        Some(after) => apply_randr_restore(conn, root, &before_layout, after)
            .map(|restored| (restored, before_layout.screen_w, before_layout.screen_h)),
        None => Err("post-reap RandR snapshot failed".to_string()),
    };
    grab.release()?;

    match restore_outcome {
        Ok((true, w, h)) => {
            eprintln!(
                "[wechat-x11] Restored retained RandR layout {w}x{h} after reaping temporary X11 clients"
            );
        }
        Ok((false, _, _)) => {}
        Err(err) => {
            eprintln!(
                "[wechat-x11] Warning: RandR verification/restore after reaping temporary X11 clients failed: {err}"
            );
        }
    }

    let after = query_x11_clients(conn).and_then(|c| u32::try_from(c.len()).ok());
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
    Ok(())
}

fn run_connected_loop(
    conn: &X11Conn,
    screen_num: usize,
    is_local_unix: bool,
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
    let reap_eligible =
        is_local_unix && has_xres && !is_wayland_session() && verify_container_xvfb_peer(conn);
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
    let mut last_viewport_check = Instant::now() - RETAINED_REAP_CHECK_INTERVAL;
    let mut viewport_dirty = true;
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
            viewport_dirty = true;
        }

        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::RandrScreenChangeNotify(_) => {
                    viewport_dirty = true;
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
                    viewport_dirty = true;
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

        let sample_viewport = window_autofit
            || viewport_dirty
            || last_viewport_check.elapsed() >= RETAINED_REAP_CHECK_INTERVAL;
        if sample_viewport {
            last_viewport_check = Instant::now();
            viewport_dirty = false;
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
        }

        maybe_reap_retained_clients(conn, root, state, reap_eligible, &mut reaper)?;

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
    fn intern(conn: &X11Conn) -> Result<Self> {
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

fn read_client_list(conn: &X11Conn, root: Window, atoms: &Atoms) -> Result<Vec<Window>> {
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
    conn: &X11Conn,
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
    conn: &X11Conn,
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
    conn: &X11Conn,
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
    conn: &X11Conn,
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
    conn: &X11Conn,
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

fn read_wm_class(conn: &X11Conn, win: Window) -> Result<String> {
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
    conn: &X11Conn,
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

fn is_transient_window(conn: &X11Conn, win: Window) -> Result<bool> {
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

fn has_auxiliary_wm_state(conn: &X11Conn, win: Window, atoms: &Atoms) -> Result<bool> {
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

fn read_maximized_state(conn: &X11Conn, win: Window, atoms: &Atoms) -> Result<MaximizedState> {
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

fn read_size_hints(conn: &X11Conn, win: Window) -> Result<SizeHints> {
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

fn move_window(conn: &X11Conn, root: Window, win: Window, x: i32, y: i32, atoms: &Atoms) {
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
    conn: &X11Conn,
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

fn set_maximized_state(conn: &X11Conn, root: Window, win: Window, atoms: &Atoms) {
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

fn clear_maximized_state(conn: &X11Conn, root: Window, win: Window, atoms: &Atoms) {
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

fn activate_window(conn: &X11Conn, root: Window, win: Window, atoms: &Atoms) {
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
    fn wayland_session_detection_scopes_reaper_to_xvfb() {
        assert!(!is_wayland_session_env(None, None));
        assert!(!is_wayland_session_env(Some(""), Some("x11")));
        assert!(is_wayland_session_env(Some("wayland-0"), Some("x11")));
        assert!(is_wayland_session_env(None, Some("wayland")));
        assert!(is_wayland_session_env(None, Some("Wayland")));
    }

    #[test]
    fn retained_reaper_policy_requires_xres_thresholds_and_backoff() {
        let mut reaper = RetainedClientReaper::default();
        let t0 = Instant::now();

        assert!(!reaper.due_for_check(t0, false));
        assert!(reaper.due_for_check(t0, true));
        reaper.record_check(t0);
        assert!(!reaper.due_for_check(t0 + Duration::from_secs(5), true));
        assert!(reaper.due_for_check(t0 + RETAINED_REAP_CHECK_INTERVAL, true));

        assert!(!reaper.should_reap(
            t0,
            RETAINED_REAP_THRESHOLD - 1,
            RETAINED_REAP_MIN_EMPTY_CLIENTS
        ));
        assert!(!reaper.should_reap(
            t0,
            RETAINED_REAP_THRESHOLD,
            RETAINED_REAP_MIN_EMPTY_CLIENTS - 1
        ));
        assert!(reaper.should_reap(t0, RETAINED_REAP_THRESHOLD, RETAINED_REAP_MIN_EMPTY_CLIENTS));

        reaper.record_reap(t0, 0);
        assert!(!reaper.should_reap(
            t0 + RETAINED_REAP_CHECK_INTERVAL,
            RETAINED_REAP_THRESHOLD,
            RETAINED_REAP_MIN_EMPTY_CLIENTS
        ));
        assert!(reaper.should_reap(
            t0 + RETAINED_REAP_NOOP_COOLDOWN,
            RETAINED_REAP_THRESHOLD,
            RETAINED_REAP_MIN_EMPTY_CLIENTS
        ));

        let t1 = t0 + RETAINED_REAP_NOOP_COOLDOWN;
        reaper.record_reap(t1, 12);
        assert!(reaper.should_reap(
            t1 + RETAINED_REAP_CHECK_INTERVAL,
            RETAINED_REAP_THRESHOLD,
            RETAINED_REAP_MIN_EMPTY_CLIENTS
        ));
    }

    #[test]
    fn container_xvfb_peer_requires_matching_pid_uid_and_exe() {
        let xvfb = std::path::Path::new(SELKIES_XVFB_BIN_PATH);
        let xorg = std::path::Path::new("/usr/bin/Xorg");
        let xwayland = std::path::Path::new("/usr/bin/Xwayland");

        assert!(is_container_xvfb_peer(42, 1000, 1000, Some(xvfb)));
        assert!(!is_container_xvfb_peer(0, 1000, 1000, Some(xvfb)));
        assert!(!is_container_xvfb_peer(-1, 1000, 1000, Some(xvfb)));
        assert!(!is_container_xvfb_peer(42, 0, 1000, Some(xvfb)));
        assert!(!is_container_xvfb_peer(42, 1000, 1000, Some(xorg)));
        assert!(!is_container_xvfb_peer(42, 1000, 1000, Some(xwayland)));
        assert!(!is_container_xvfb_peer(42, 1000, 1000, None));
    }

    #[test]
    fn parses_randr_screen_info_physical_size() {
        let mut reply = vec![0u8; 32];
        reply[20..22].copy_from_slice(&2u16.to_ne_bytes());
        reply[22..24].copy_from_slice(&1u16.to_ne_bytes());
        for (w, h, mm_w, mm_h) in [(1024u16, 768u16, 271u16, 203u16), (1920, 1080, 508, 286)] {
            for field in [w, h, mm_w, mm_h] {
                reply.extend_from_slice(&field.to_ne_bytes());
            }
        }
        assert_eq!(
            parse_randr_screen_info_mm(&reply, 1920, 1080),
            Some((508, 286))
        );
        assert_eq!(parse_randr_screen_info_mm(&reply, 3840, 1080), None);
        reply[22..24].copy_from_slice(&2u16.to_ne_bytes());
        assert_eq!(parse_randr_screen_info_mm(&reply, 1920, 1080), None);
        assert_eq!(parse_randr_screen_info_mm(&reply[..20], 1920, 1080), None);
    }

    #[test]
    fn randr_restore_steps_order_grow_apply_and_shrink_safely() {
        let make_mode =
            |id: u32, width: u16, height: u16, dot_clock: u32, name: &[u8]| randr::ModeInfo {
                id,
                width,
                height,
                dot_clock,
                hsync_start: width + 48,
                hsync_end: width + 80,
                htotal: width + 160,
                hskew: 0,
                vsync_start: height + 3,
                vsync_end: height + 8,
                vtotal: height + 20,
                name_len: name.len() as u16,
                mode_flags: randr::ModeFlag::from(0u32),
            };
        let make_layout = |w: u16, h: u16, name: &[u8]| RandrLayoutSnapshot {
            screen_w: w,
            screen_h: h,
            mm_w: u32::from(w) / 4,
            mm_h: u32::from(h) / 4,
            crtcs: vec![ActiveCrtcSnapshot {
                crtc: 10,
                x: 0,
                y: 0,
                rotation: randr::Rotation::ROTATE0,
                outputs: vec![20],
                mode_info: make_mode(42, w, h, 148_500_000, name),
                mode_name: name.to_vec(),
            }],
        };

        let large = make_layout(1920, 1080, b"1920x1080");
        let small = make_layout(1280, 720, b"1280x720");
        let wide_short = make_layout(1920, 720, b"1920x720");
        let narrow_tall = make_layout(1280, 1080, b"1280x1080");

        assert_eq!(
            plan_randr_restore_steps(&large, &large),
            RandrRestoreSteps {
                grow_screen: None,
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: Vec::new(),
                final_screen: None,
            }
        );

        assert_eq!(
            plan_randr_restore_steps(&large, &small),
            RandrRestoreSteps {
                grow_screen: Some((1920, 1080)),
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: vec![10],
                final_screen: None,
            }
        );

        assert_eq!(
            plan_randr_restore_steps(&small, &large),
            RandrRestoreSteps {
                grow_screen: None,
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: vec![10],
                final_screen: Some((1280, 720)),
            }
        );

        assert_eq!(
            plan_randr_restore_steps(&narrow_tall, &wide_short),
            RandrRestoreSteps {
                grow_screen: Some((1920, 1080)),
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: vec![10],
                final_screen: Some((1280, 1080)),
            }
        );

        let mut same_name_diff_refresh = large.clone();
        same_name_diff_refresh.crtcs[0].mode_info.dot_clock = 74_250_000;
        assert!(!randr_layouts_match(&large, &same_name_diff_refresh));
        assert_eq!(
            plan_randr_restore_steps(&large, &same_name_diff_refresh),
            RandrRestoreSteps {
                grow_screen: None,
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: vec![10],
                final_screen: None,
            }
        );

        let mut extra_crtc = large.clone();
        extra_crtc.crtcs.push(ActiveCrtcSnapshot {
            crtc: 11,
            x: 0,
            y: 0,
            rotation: randr::Rotation::ROTATE0,
            outputs: vec![21],
            mode_info: make_mode(43, 800, 600, 40_000_000, b"800x600"),
            mode_name: b"800x600".to_vec(),
        });
        assert!(!randr_layouts_match(&large, &extra_crtc));
        assert_eq!(
            plan_randr_restore_steps(&large, &extra_crtc),
            RandrRestoreSteps {
                grow_screen: None,
                crtcs_to_disable: vec![11],
                crtcs_to_apply: Vec::new(),
                final_screen: None,
            }
        );

        let mut diff_mm = large.clone();
        diff_mm.mm_w += 20;
        assert!(!randr_layouts_match(&large, &diff_mm));
        assert_eq!(
            plan_randr_restore_steps(&large, &diff_mm),
            RandrRestoreSteps {
                grow_screen: None,
                crtcs_to_disable: Vec::new(),
                crtcs_to_apply: vec![10],
                final_screen: Some((1920, 1080)),
            }
        );
    }

    #[test]
    fn probe_reports_x11_max_clients_setup_failure() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-probe-maxclients-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xtest");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = stream.set_nonblocking(false);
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

        let display = sock_path.to_string_lossy().into_owned();
        let err = probe_new_client_for_display(Some(&display), Duration::from_secs(2)).unwrap_err();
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

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-probe-hang-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xhang");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let _stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let display = sock_path.to_string_lossy().into_owned();
        let started = Instant::now();
        let err =
            probe_new_client_for_display(Some(&display), Duration::from_millis(150)).unwrap_err();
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

    #[test]
    fn probe_times_out_when_x11_accept_queue_is_full() {
        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-probe-backlog-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xbacklog");
        let _ = std::fs::remove_file(&sock_path);
        let path_str = sock_path.to_string_lossy().into_owned();

        let listen_fd = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0);
            let owned = OwnedFd::from_raw_fd(fd);
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
            for (dst, &src) in addr.sun_path.iter_mut().zip(path_str.as_bytes().iter()) {
                *dst = src as libc::c_char;
            }
            let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_str.len() + 1)
                as libc::socklen_t;
            assert_eq!(
                libc::bind(
                    owned.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast(),
                    len
                ),
                0
            );
            assert_eq!(libc::listen(owned.as_raw_fd(), 1), 0);
            owned
        };

        let mut fillers = Vec::new();
        for _ in 0..16 {
            match connect_unix_bounded(&path_str, Instant::now() + Duration::from_millis(5), None) {
                Ok((stream, _)) => fillers.push(stream),
                Err(_) => break,
            }
        }
        assert!(!fillers.is_empty(), "expected at least one queued client");

        let display = path_str.clone();
        let started = Instant::now();
        let err =
            probe_new_client_for_display(Some(&display), Duration::from_millis(150)).unwrap_err();
        let elapsed = started.elapsed();

        drop(fillers);
        drop(listen_fd);
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            elapsed < Duration::from_secs(1),
            "pre-accept probe exceeded timeout budget: {elapsed:?}"
        );
        assert!(
            err.to_ascii_lowercase().contains("timed out"),
            "expected pre-accept timeout error, got: {err}"
        );
    }

    #[test]
    fn probe_times_out_when_xauthority_stalls() {
        const CHILD_DISPLAY_ENV: &str = "WECHAT_SUPERVISOR_TEST_XAUTH_DISPLAY";
        if let Ok(display) = std::env::var(CHILD_DISPLAY_ENV) {
            for attempt in 0..4 {
                let started = Instant::now();
                let err = probe_new_client_for_display(Some(&display), Duration::from_millis(120))
                    .unwrap_err();
                let elapsed = started.elapsed();
                assert!(
                    elapsed < Duration::from_secs(1),
                    "xauth stall attempt {attempt} exceeded timeout budget: {elapsed:?}"
                );
                assert!(
                    err.to_ascii_lowercase().contains("timed out"),
                    "expected xauth timeout error on attempt {attempt}, got: {err}"
                );
            }
            assert_eq!(
                XAUTH_WORKER_SPAWNS.load(Ordering::SeqCst),
                1,
                "repeated xauth timeouts must not accumulate detached worker threads"
            );
            return;
        }

        use std::ffi::CString;
        use std::os::unix::net::UnixListener;
        use std::process::Command;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-xauth-stall-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xxauth");
        let fifo_path = dir.join("Xauthority.fifo");
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_file(&fifo_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let c_fifo = CString::new(fifo_path.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        listener.set_nonblocking(true).unwrap();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let _stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let exe = std::env::current_exe().unwrap();
        let display = sock_path.to_string_lossy().into_owned();
        let output = Command::new(exe)
            .args([
                "--exact",
                "x11_window::tests::probe_times_out_when_xauthority_stalls",
                "--nocapture",
            ])
            .env(CHILD_DISPLAY_ENV, &display)
            .env("XAUTHORITY", &fifo_path)
            .output()
            .unwrap();

        let _ = done_tx.send(());
        let _ = server.join();
        let _ = std::fs::remove_file(&fifo_path);
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(
            output.status.success(),
            "xauth stall child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn watcher_cancels_promptly_on_shutdown_while_server_withholds_reply() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-shutdown-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xshutdown");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        let (accepted_tx, accepted_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let _stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            let _ = accepted_tx.send(());
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });

        let shutdown = Arc::new(AtomicBool::new(false));
        let display = sock_path.to_string_lossy().into_owned();
        let shutdown_clone = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || {
            connect_display_bounded(
                Some(&display),
                Duration::from_secs(10),
                Duration::from_secs(10),
                false,
                Some(shutdown_clone),
            )
            .map(|_| ())
        });

        accepted_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server accepted watcher connection");
        let started = Instant::now();
        shutdown.store(true, Ordering::SeqCst);
        let result = worker.join().unwrap();
        let elapsed = started.elapsed();

        let _ = done_tx.send(());
        let _ = server.join();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert!(result.is_err());
        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown took too long while X server withheld reply: {elapsed:?}"
        );

        let (a, _b) = UnixStream::pair().unwrap();
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let shutdown2_clone = Arc::clone(&shutdown2);
        let poll_worker = std::thread::spawn(move || {
            poll_fd_bounded(
                a.as_raw_fd(),
                libc::POLLIN,
                Instant::now() + Duration::from_secs(10),
                Some(shutdown2_clone.as_ref()),
            )
        });
        std::thread::sleep(Duration::from_millis(50));
        let started2 = Instant::now();
        shutdown2.store(true, Ordering::SeqCst);
        let poll_res = poll_worker.join().unwrap();
        let elapsed2 = started2.elapsed();
        assert_eq!(poll_res.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(
            elapsed2 < Duration::from_millis(500),
            "reply wait took too long to cancel on shutdown: {elapsed2:?}"
        );
    }

    fn minimal_x11_setup_success_reply() -> Vec<u8> {
        let mut reply = vec![0u8; 88];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&11u16.to_ne_bytes());
        reply[6..8].copy_from_slice(&20u16.to_ne_bytes());
        reply[12..16].copy_from_slice(&0x0020_0000u32.to_ne_bytes());
        reply[16..20].copy_from_slice(&0x001f_ffffu32.to_ne_bytes());
        reply[26..28].copy_from_slice(&65535u16.to_ne_bytes());
        reply[28] = 1;
        reply[29] = 1;
        reply[32] = 32;
        reply[33] = 32;
        reply[34] = 8;
        reply[35] = 255;
        reply[40] = 24;
        reply[41] = 32;
        reply[42] = 32;
        reply[48..52].copy_from_slice(&1u32.to_ne_bytes());
        reply[52..56].copy_from_slice(&1u32.to_ne_bytes());
        reply[56..60].copy_from_slice(&0x00ff_ffffu32.to_ne_bytes());
        reply[68..70].copy_from_slice(&1280u16.to_ne_bytes());
        reply[70..72].copy_from_slice(&720u16.to_ne_bytes());
        reply[72..74].copy_from_slice(&339u16.to_ne_bytes());
        reply[74..76].copy_from_slice(&191u16.to_ne_bytes());
        reply[76..78].copy_from_slice(&1u16.to_ne_bytes());
        reply[78..80].copy_from_slice(&1u16.to_ne_bytes());
        reply[80..84].copy_from_slice(&1u32.to_ne_bytes());
        reply[86] = 24;
        reply
    }

    #[test]
    fn server_grab_guard_returns_err_on_acquire_and_release_timeouts() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "wechat-supervisor-x11-grab-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("Xgrab");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let (opcodes_tx, opcodes_rx) = mpsc::channel::<Vec<u8>>();
        let server = std::thread::spawn(move || {
            let accept_one = |listener: &UnixListener| -> Option<UnixStream> {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match listener.accept() {
                        Ok((s, _)) => return Some(s),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return None;
                            }
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return None,
                    }
                }
            };

            let handshake = |s: &mut UnixStream| -> bool {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut setup_hdr = [0u8; 12];
                if s.read_exact(&mut setup_hdr).is_err() {
                    return false;
                }
                let auth_name_len = u16::from_ne_bytes([setup_hdr[6], setup_hdr[7]]) as usize;
                let auth_data_len = u16::from_ne_bytes([setup_hdr[8], setup_hdr[9]]) as usize;
                let pad = |n: usize| (4 - (n % 4)) % 4;
                let auth_len =
                    auth_name_len + pad(auth_name_len) + auth_data_len + pad(auth_data_len);
                let mut auth_buf = vec![0u8; auth_len];
                s.read_exact(&mut auth_buf).is_ok()
                    && s.write_all(&minimal_x11_setup_success_reply()).is_ok()
            };

            let Some(mut s1) = accept_one(&listener) else {
                return;
            };
            if !handshake(&mut s1) {
                return;
            }
            let mut seen = Vec::new();
            let mut req = [0u8; 4];
            while s1.read_exact(&mut req).is_ok() {
                seen.push(req[0]);
            }
            let _ = opcodes_tx.send(seen);

            let Some(mut s2) = accept_one(&listener) else {
                return;
            };
            if !handshake(&mut s2) {
                return;
            }
            let mut grab_req = [0u8; 4];
            let mut focus_req = [0u8; 4];
            if s2.read_exact(&mut grab_req).is_ok() && s2.read_exact(&mut focus_req).is_ok() {
                let mut focus_reply = [0u8; 32];
                focus_reply[0] = 1;
                focus_reply[2..4].copy_from_slice(&2u16.to_ne_bytes());
                let _ = s2.write_all(&focus_reply);
            }
            let mut seen2 = Vec::new();
            while s2.read_exact(&mut req).is_ok() {
                seen2.push(req[0]);
            }
            let _ = opcodes_tx.send(seen2);

            let Some(mut s3) = accept_one(&listener) else {
                return;
            };
            if !handshake(&mut s3) {
                return;
            }
            if s3.read_exact(&mut grab_req).is_ok() && s3.read_exact(&mut focus_req).is_ok() {
                let mut err_pkt = [0u8; 32];
                err_pkt[0] = 0;
                err_pkt[1] = 10;
                err_pkt[2..4].copy_from_slice(&1u16.to_ne_bytes());
                err_pkt[10] = 36;
                let _ = s3.write_all(&err_pkt);
                let mut focus_reply = [0u8; 32];
                focus_reply[0] = 1;
                focus_reply[2..4].copy_from_slice(&2u16.to_ne_bytes());
                let _ = s3.write_all(&focus_reply);
            }
            let mut seen3 = Vec::new();
            while s3.read_exact(&mut req).is_ok() {
                seen3.push(req[0]);
            }
            let _ = opcodes_tx.send(seen3);
        });

        let display = sock_path.to_string_lossy().into_owned();

        let (conn1, _, _) = connect_display_bounded(
            Some(&display),
            Duration::from_secs(2),
            Duration::from_millis(120),
            false,
            None,
        )
        .unwrap();
        let acquire_err = ServerGrabGuard::acquire(&conn1).err();
        drop(conn1);
        assert!(
            acquire_err.is_some(),
            "acquire must fail when sync reply times out"
        );
        let seen1 = opcodes_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            seen1.contains(&36),
            "expected GrabServer (36), got {seen1:?}"
        );
        assert!(
            seen1.contains(&37),
            "expected drop UngrabServer (37), got {seen1:?}"
        );

        let (conn2, _, _) = connect_display_bounded(
            Some(&display),
            Duration::from_secs(2),
            Duration::from_millis(120),
            false,
            None,
        )
        .unwrap();
        let guard2 = ServerGrabGuard::acquire(&conn2).unwrap();
        let release_err = guard2.release().err();
        drop(conn2);
        assert!(
            release_err.is_some(),
            "release must fail when ungrab sync reply times out"
        );
        let seen2 = opcodes_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            seen2.contains(&37),
            "expected UngrabServer (37), got {seen2:?}"
        );

        let (conn3, _, _) = connect_display_bounded(
            Some(&display),
            Duration::from_secs(2),
            Duration::from_millis(120),
            false,
            None,
        )
        .unwrap();
        let rejected_err = ServerGrabGuard::acquire(&conn3).err();
        drop(conn3);
        assert!(
            rejected_err.is_some(),
            "acquire must fail when server rejects GrabServer with X11 error"
        );
        let _ = opcodes_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let _ = server.join();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);
    }
}
