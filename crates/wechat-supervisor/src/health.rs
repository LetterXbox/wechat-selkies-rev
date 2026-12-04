use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::x11_window;

const X11_HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const X11_HEALTH_CACHE_OK_TTL: Duration = Duration::from_secs(5);
const X11_HEALTH_CACHE_ERR_TTL: Duration = Duration::from_secs(1);

type DisplayProbeFn = Arc<dyn Fn() -> std::result::Result<(), String> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub status: String,
    pub wechat_running: bool,
    pub wechat_pid: Option<u32>,
    pub wechat_version: Option<String>,
    pub display_connected: bool,
    pub display_accepting_clients: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_probe_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x11_clients: Option<u32>,
    pub viewport: Option<(u16, u16)>,
    pub auto_start: bool,
    pub uptime_secs: u64,
}

#[derive(Debug, Clone)]
struct CachedProbe {
    checked_at: Instant,
    result: std::result::Result<(), String>,
}

#[derive(Debug)]
struct ProbeState {
    cached: Option<CachedProbe>,
    in_flight: Option<mpsc::Receiver<(Instant, std::result::Result<(), String>)>>,
}

pub struct SharedState {
    started_at: Instant,
    inner: Mutex<InnerState>,
    probe_state: Mutex<ProbeState>,
    probe_timeout: Duration,
    display_probe: DisplayProbeFn,
    pub restart_requested: AtomicBool,
    pub fit_requested: AtomicBool,
    pub shutdown: Arc<AtomicBool>,
}

impl fmt::Debug for SharedState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedState")
            .field("started_at", &self.started_at)
            .field("inner", &self.inner)
            .field("probe_timeout", &self.probe_timeout)
            .field("restart_requested", &self.restart_requested)
            .field("fit_requested", &self.fit_requested)
            .field("shutdown", &self.shutdown)
            .finish()
    }
}

#[derive(Debug)]
struct InnerState {
    wechat_pid: Option<u32>,
    wechat_version: Option<String>,
    display_connected: bool,
    x11_clients: Option<u32>,
    viewport: Option<(u16, u16)>,
    auto_start: bool,
}

impl SharedState {
    pub fn new(auto_start: bool, wechat_version: Option<String>) -> Self {
        Self::new_with_probe_timeout(
            auto_start,
            wechat_version,
            X11_HEALTH_PROBE_TIMEOUT,
            Arc::new(|| x11_window::probe_new_client(X11_HEALTH_PROBE_TIMEOUT)),
        )
    }

    #[cfg(test)]
    pub fn new_with_probe(
        auto_start: bool,
        wechat_version: Option<String>,
        display_probe: DisplayProbeFn,
    ) -> Self {
        Self::new_with_probe_timeout(
            auto_start,
            wechat_version,
            X11_HEALTH_PROBE_TIMEOUT,
            display_probe,
        )
    }

    pub fn new_with_probe_timeout(
        auto_start: bool,
        wechat_version: Option<String>,
        probe_timeout: Duration,
        display_probe: DisplayProbeFn,
    ) -> Self {
        Self {
            started_at: Instant::now(),
            inner: Mutex::new(InnerState {
                wechat_pid: None,
                wechat_version,
                display_connected: false,
                x11_clients: None,
                viewport: None,
                auto_start,
            }),
            probe_state: Mutex::new(ProbeState {
                cached: None,
                in_flight: None,
            }),
            probe_timeout,
            display_probe,
            restart_requested: AtomicBool::new(false),
            fit_requested: AtomicBool::new(false),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_wechat_pid(&self, pid: Option<u32>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.wechat_pid = pid;
        }
    }

    pub fn set_display_state(&self, connected: bool, viewport: Option<(u16, u16)>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.display_connected = connected;
            if !connected {
                guard.x11_clients = None;
            }
            if viewport.is_some() {
                guard.viewport = viewport;
            }
        }
    }

    pub fn set_x11_clients(&self, clients: Option<u32>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.x11_clients = clients;
        }
    }

    fn check_display_accepting_clients(&self) -> (bool, Option<String>) {
        let mut state = self.probe_state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = state.in_flight.take() {
            match rx.try_recv() {
                Ok((completed_at, result)) => {
                    state.cached = Some(CachedProbe {
                        checked_at: completed_at,
                        result,
                    });
                }
                Err(mpsc::TryRecvError::Empty) => {
                    state.in_flight = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        }

        if let Some(entry) = state.cached.as_ref() {
            let ttl = if entry.result.is_ok() {
                X11_HEALTH_CACHE_OK_TTL
            } else {
                X11_HEALTH_CACHE_ERR_TTL
            };
            if entry.checked_at.elapsed() < ttl {
                return match &entry.result {
                    Ok(()) => (true, None),
                    Err(err) => (false, Some(err.clone())),
                };
            }
        }

        if let Some(rx) = state.in_flight.take() {
            match rx.recv_timeout(self.probe_timeout) {
                Ok((completed_at, result)) => {
                    state.cached = Some(CachedProbe {
                        checked_at: completed_at,
                        result: result.clone(),
                    });
                    let ttl = if result.is_ok() {
                        X11_HEALTH_CACHE_OK_TTL
                    } else {
                        X11_HEALTH_CACHE_ERR_TTL
                    };
                    if completed_at.elapsed() < ttl {
                        return match result {
                            Ok(()) => (true, None),
                            Err(err) => (false, Some(err)),
                        };
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    state.in_flight = Some(rx);
                    let err = "X11 health probe timed out".to_string();
                    state.cached = Some(CachedProbe {
                        checked_at: Instant::now(),
                        result: Err(err.clone()),
                    });
                    return (false, Some(err));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }

        let probe_fn = Arc::clone(&self.display_probe);
        let (tx, rx) = mpsc::channel();
        if let Err(err) = std::thread::Builder::new()
            .name("x11-health-probe".to_string())
            .spawn(move || {
                let res = probe_fn();
                let _ = tx.send((Instant::now(), res));
            })
        {
            let msg = format!("X11 health probe thread spawn failed: {err}");
            state.cached = Some(CachedProbe {
                checked_at: Instant::now(),
                result: Err(msg.clone()),
            });
            return (false, Some(msg));
        }

        let (checked_at, result) = match rx.recv_timeout(self.probe_timeout) {
            Ok((completed_at, result)) => (completed_at, result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                state.in_flight = Some(rx);
                (
                    Instant::now(),
                    Err("X11 health probe timed out".to_string()),
                )
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => (
                Instant::now(),
                Err("X11 health probe terminated unexpectedly".to_string()),
            ),
        };
        state.cached = Some(CachedProbe {
            checked_at,
            result: result.clone(),
        });
        match result {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        }
    }

    pub fn snapshot(&self) -> HealthSnapshot {
        let (display_accepting_clients, display_probe_error) =
            self.check_display_accepting_clients();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let wechat_running = guard.wechat_pid.is_some();
        let healthy = (!guard.auto_start || wechat_running) && display_accepting_clients;
        HealthSnapshot {
            status: if healthy {
                "ok".to_string()
            } else {
                "degraded".to_string()
            },
            wechat_running,
            wechat_pid: guard.wechat_pid,
            wechat_version: guard.wechat_version.clone(),
            display_connected: guard.display_connected,
            display_accepting_clients,
            display_probe_error,
            x11_clients: guard.x11_clients,
            viewport: guard.viewport,
            auto_start: guard.auto_start,
            uptime_secs: self.started_at.elapsed().as_secs(),
        }
    }
}

pub fn spawn_http_server(port: u16, state: Arc<SharedState>) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .with_context(|| format!("failed to bind health/control server on 127.0.0.1:{port}"))?;
    let _ = spawn_http_server_with_listener(listener, state)?;
    Ok(())
}

fn spawn_http_server_with_listener(
    listener: TcpListener,
    state: Arc<SharedState>,
) -> Result<std::thread::JoinHandle<()>> {
    listener.set_nonblocking(true)?;

    let handle = std::thread::Builder::new()
        .name("health-http".to_string())
        .spawn(move || {
            while !state.shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = handle_connection(stream, &state);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })?;

    Ok(handle)
}

fn handle_connection(mut stream: TcpStream, state: &SharedState) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let (status_line, body) = route_request(method, path, state);
    write_http_response(&mut stream, status_line, &body)
}

fn route_request(method: &str, path: &str, state: &SharedState) -> (&'static str, String) {
    match (method, path) {
        ("GET", "/healthz") | ("GET", "/readyz") => {
            let snap = state.snapshot();
            let code = if snap.status == "ok" {
                "200 OK"
            } else {
                "503 Service Unavailable"
            };
            let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
            (code, body)
        }
        ("POST", "/control/restart") => {
            state.restart_requested.store(true, Ordering::SeqCst);
            ("202 Accepted", r#"{"accepted":"restart"}"#.to_string())
        }
        ("POST", "/control/fit-window") => {
            state.fit_requested.store(true, Ordering::SeqCst);
            ("202 Accepted", r#"{"accepted":"fit-window"}"#.to_string())
        }
        _ => ("404 Not Found", r#"{"error":"not_found"}"#.to_string()),
    }
}

fn write_http_response(stream: &mut TcpStream, status_line: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn loopback_agent(http_status_as_error: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(4)))
        .proxy(None)
        .http_status_as_error(http_status_as_error)
        .build()
        .into()
}

pub fn probe_health(port: u16) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/healthz");
    let agent = loopback_agent(false);
    let mut resp = agent
        .get(&url)
        .call()
        .with_context(|| "healthcheck request failed")?;
    let status = resp.status().as_u16();
    if status == 200 {
        return Ok(());
    }
    let body = resp.body_mut().read_to_string().unwrap_or_default();
    if body.is_empty() {
        bail!("healthcheck returned HTTP {status}");
    }
    bail!("healthcheck returned HTTP {status}: {body}");
}

fn fetch_status(port: u16) -> Result<String> {
    let url = format!("http://127.0.0.1:{port}/healthz");
    let agent = loopback_agent(false);
    let mut resp = agent
        .get(&url)
        .call()
        .with_context(|| "status request failed")?;
    Ok(resp.body_mut().read_to_string()?)
}

pub fn print_status(port: u16) -> Result<()> {
    let body = fetch_status(port)?;
    println!("{body}");
    Ok(())
}

pub fn send_control(port: u16, action: &str) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}/control/{action}");
    let agent = loopback_agent(true);
    let resp = agent
        .post(&url)
        .send_empty()
        .with_context(|| format!("control action '{action}' failed"))?;
    if resp.status().as_u16() >= 300 {
        bail!(
            "control action '{action}' returned HTTP {}",
            resp.status().as_u16()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const CHILD_PORT_ENV: &str = "WECHAT_SUPERVISOR_TEST_HEALTH_PORT";
    const CHILD_PHASE_ENV: &str = "WECHAT_SUPERVISOR_TEST_HEALTH_PHASE";

    struct ServerGuard {
        state: Arc<SharedState>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            self.state.shutdown.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn run_proxy_probe_child(port: u16, phase: &str) {
        let exe = std::env::current_exe().unwrap();
        let output = Command::new(exe)
            .args([
                "--exact",
                "health::tests::loopback_requests_ignore_http_proxy_env",
                "--nocapture",
            ])
            .env_clear()
            .env(CHILD_PORT_ENV, port.to_string())
            .env(CHILD_PHASE_ENV, phase)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("http_proxy", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("https_proxy", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("all_proxy", "http://127.0.0.1:1")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child phase '{phase}' failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn ok_probe() -> DisplayProbeFn {
        Arc::new(|| Ok(()))
    }

    fn err_probe(msg: &str) -> DisplayProbeFn {
        let msg = msg.to_string();
        Arc::new(move || Err(msg.clone()))
    }

    #[test]
    fn health_is_degraded_until_wechat_running_when_autostart_enabled() {
        let state = SharedState::new_with_probe(true, Some("4.1.13.29".to_string()), ok_probe());
        let (code, body) = route_request("GET", "/healthz", &state);
        assert_eq!(code, "503 Service Unavailable");
        let snap: HealthSnapshot = serde_json::from_str(&body).unwrap();
        assert_eq!(snap.status, "degraded");
        assert!(!snap.wechat_running);
        assert!(snap.display_accepting_clients);

        state.set_wechat_pid(Some(4242));
        let (code, body) = route_request("GET", "/healthz", &state);
        assert_eq!(code, "200 OK");
        let snap: HealthSnapshot = serde_json::from_str(&body).unwrap();
        assert_eq!(snap.status, "ok");
        assert_eq!(snap.wechat_pid, Some(4242));
        assert!(snap.display_accepting_clients);
        assert_eq!(snap.display_probe_error, None);
    }

    #[test]
    fn health_is_degraded_when_display_rejects_new_clients_even_if_connected() {
        let state = SharedState::new_with_probe(
            true,
            Some("4.1.13.29".to_string()),
            err_probe("X11 setup failed: 'Maximum number of clients reached'"),
        );
        state.set_wechat_pid(Some(4242));
        state.set_display_state(true, Some((1920, 1080)));
        state.set_x11_clients(Some(256));

        let (code, body) = route_request("GET", "/healthz", &state);
        assert_eq!(code, "503 Service Unavailable");
        let snap: HealthSnapshot = serde_json::from_str(&body).unwrap();
        assert_eq!(snap.status, "degraded");
        assert!(snap.wechat_running);
        assert!(snap.display_connected);
        assert!(!snap.display_accepting_clients);
        assert_eq!(snap.x11_clients, Some(256));
        assert!(snap
            .display_probe_error
            .as_deref()
            .is_some_and(|e| e.contains("Maximum number of clients reached")));
    }

    #[test]
    fn health_is_ok_without_wechat_when_autostart_disabled() {
        let state = SharedState::new_with_probe(false, None, ok_probe());
        let (code, _) = route_request("GET", "/healthz", &state);
        assert_eq!(code, "200 OK");

        let broken_display =
            SharedState::new_with_probe(false, None, err_probe("X11 connect failed"));
        let (code, _) = route_request("GET", "/healthz", &broken_display);
        assert_eq!(code, "503 Service Unavailable");
    }

    #[test]
    fn health_probe_results_are_cached_between_rapid_requests() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let state = SharedState::new_with_probe(
            false,
            None,
            Arc::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        );
        for _ in 0..5 {
            let (code, _) = route_request("GET", "/healthz", &state);
            assert_eq!(code, "200 OK");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn control_routes_set_atomic_flags() {
        let state = SharedState::new_with_probe(true, None, ok_probe());
        let (code, _) = route_request("POST", "/control/restart", &state);
        assert_eq!(code, "202 Accepted");
        assert!(state.restart_requested.load(Ordering::SeqCst));

        let (code, _) = route_request("POST", "/control/fit-window", &state);
        assert_eq!(code, "202 Accepted");
        assert!(state.fit_requested.load(Ordering::SeqCst));
    }

    #[test]
    fn probe_health_error_includes_degraded_body() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(SharedState::new_with_probe(
            true,
            None,
            err_probe("Maximum number of clients reached"),
        ));
        state.set_wechat_pid(Some(4242));
        let handle = spawn_http_server_with_listener(listener, Arc::clone(&state)).unwrap();
        let _server = ServerGuard {
            state: Arc::clone(&state),
            handle: Some(handle),
        };

        let err = probe_health(port).unwrap_err().to_string();
        assert!(err.contains("HTTP 503"), "unexpected error: {err}");
        assert!(
            err.contains("Maximum number of clients reached"),
            "missing probe detail in error: {err}"
        );
    }

    #[test]
    fn health_probe_bounds_stalled_probe_without_blocking_control_routes() {
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls_clone = Arc::clone(&calls);
        let state = Arc::new(SharedState::new_with_probe_timeout(
            false,
            None,
            Duration::from_millis(120),
            Arc::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                Ok(())
            }),
        ));

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = spawn_http_server_with_listener(listener, Arc::clone(&state)).unwrap();
        let _server = ServerGuard {
            state: Arc::clone(&state),
            handle: Some(handle),
        };

        let started = Instant::now();
        let err = probe_health(port).unwrap_err().to_string();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "stalled probe exceeded timeout budget: {elapsed:?}"
        );
        assert!(err.contains("timed out"), "unexpected error: {err}");

        send_control(port, "restart").unwrap();
        assert!(state.restart_requested.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = release_tx.send(());
    }

    #[test]
    fn loopback_requests_ignore_http_proxy_env() {
        if let (Ok(port_str), Ok(phase)) = (
            std::env::var(CHILD_PORT_ENV),
            std::env::var(CHILD_PHASE_ENV),
        ) {
            let port: u16 = port_str.parse().unwrap();
            match phase.as_str() {
                "degraded" => {
                    assert!(probe_health(port).is_err());
                    let degraded: HealthSnapshot =
                        serde_json::from_str(&fetch_status(port).unwrap()).unwrap();
                    assert_eq!(degraded.status, "degraded");
                }
                "healthy" => {
                    probe_health(port).unwrap();
                    let healthy: HealthSnapshot =
                        serde_json::from_str(&fetch_status(port).unwrap()).unwrap();
                    assert_eq!(healthy.status, "ok");
                    send_control(port, "restart").unwrap();
                }
                other => panic!("unexpected test phase: {other}"),
            }
            return;
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(SharedState::new_with_probe(
            true,
            Some("4.1.13.29".to_string()),
            ok_probe(),
        ));
        let handle = spawn_http_server_with_listener(listener, Arc::clone(&state)).unwrap();
        let _server = ServerGuard {
            state: Arc::clone(&state),
            handle: Some(handle),
        };

        run_proxy_probe_child(port, "degraded");

        state.set_wechat_pid(Some(4242));
        run_proxy_probe_child(port, "healthy");
        assert!(state.restart_requested.load(Ordering::SeqCst));
    }

    #[test]
    fn expired_late_probe_result_is_not_served_as_fresh() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let state = SharedState::new_with_probe(
            false,
            None,
            Arc::new(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Err("Maximum number of clients reached".to_string())
            }),
        );

        let (tx, rx) = mpsc::channel();
        let expired_at = Instant::now()
            .checked_sub(X11_HEALTH_CACHE_OK_TTL + Duration::from_secs(1))
            .unwrap();
        tx.send((expired_at, Ok(()))).unwrap();
        state.probe_state.lock().unwrap().in_flight = Some(rx);

        let snap = state.snapshot();
        assert_eq!(snap.status, "degraded");
        assert!(!snap.display_accepting_clients);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
