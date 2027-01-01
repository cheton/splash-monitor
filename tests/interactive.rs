//! Interactive lifecycle in a real pty: alternate screen, key handling, exit.
//!
//! The pty buffer is small, so the master side must be drained continuously
//! while the child renders: a full buffer blocks its writes and it never gets
//! to read the key.

mod common;

use std::os::unix::io::FromRawFd;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const FRAME_TIMEOUT: Duration = Duration::from_secs(20);
const FRAME_START: &[u8] = b"\x1b[H\x1b[J";

struct ScreenFrame {
    raw: String,
    screen: String,
    end: usize,
}

/// Master side of a pty plus a reader thread that never stops draining it.
struct Pty {
    master: libc::c_int,
    bytes: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl Pty {
    /// Opens a `rows` x `cols` pty and returns the master plus the slave copy
    /// that the child should inherit.
    fn open(rows: u16, cols: u16) -> (Self, libc::c_int) {
        let mut master: libc::c_int = 0;
        let mut slave: libc::c_int = 0;
        let mut window = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut window,
            )
        };
        assert_eq!(opened, 0, "openpty failed");

        let bytes = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let reader_bytes = Arc::clone(&bytes);
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || loop {
            let mut buffer = [0u8; 4096];
            let read = unsafe {
                libc::read(
                    master,
                    buffer.as_mut_ptr() as *mut libc::c_void,
                    buffer.len(),
                )
            };
            if read > 0 {
                reader_bytes
                    .lock()
                    .expect("bytes lock")
                    .extend_from_slice(&buffer[..read as usize]);
                continue;
            }
            if read == 0
                || (read < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EIO))
            {
                break; // EOF or EIO: the slave side closed
            }
            if reader_done.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        });

        (
            Pty {
                master,
                bytes,
                done,
                reader: Some(reader),
            },
            slave,
        )
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().expect("bytes lock")).to_string()
    }

    /// Wait for a complete frame after `after`, not just a substring somewhere
    /// in the accumulated stream. Grid emits its final cursor move only after
    /// all rows, and emits it twice when the last row itself has content.
    fn frame_after(&self, after: usize, cols: usize, rows: usize) -> ScreenFrame {
        let end_marker = format!("\x1b[{rows};1H");
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut previous_len = 0;
        let mut last_change = Instant::now();
        while Instant::now() < deadline {
            {
                let bytes = self.bytes.lock().expect("bytes lock");
                if bytes.len() != previous_len {
                    previous_len = bytes.len();
                    last_change = Instant::now();
                }
                let mut cursor = after;
                while cursor <= bytes.len() {
                    let Some(relative_start) = find_bytes(&bytes[cursor..], FRAME_START) else {
                        break;
                    };
                    let start = cursor + relative_start;
                    let remaining = &bytes[start + FRAME_START.len()..];
                    let next_frame = find_bytes(remaining, FRAME_START)
                        .map(|offset| start + FRAME_START.len() + offset);
                    let body = &bytes[start..next_frame.unwrap_or(bytes.len())];
                    let markers: Vec<usize> = body
                        .windows(end_marker.len())
                        .enumerate()
                        .filter_map(|(offset, part)| {
                            (part == end_marker.as_bytes()).then_some(offset)
                        })
                        .collect();
                    if let Some(last) = markers.last() {
                        // A blank last row has only the final cursor move.
                        // In that case let the stream settle before accepting
                        // it, so a split last row cannot masquerade as a frame.
                        if markers.len() >= 2
                            || next_frame.is_some()
                            || last_change.elapsed() >= Duration::from_millis(100)
                        {
                            let end = start + *last + end_marker.len();
                            let raw = String::from_utf8(bytes[start..end].to_vec())
                                .expect("complete frame is UTF-8");
                            let screen = common::grid_rows(&raw, cols, rows).join("\n");
                            if screen.contains("q: quit") {
                                return ScreenFrame { raw, screen, end };
                            }
                        }
                    }
                    if let Some(next_frame) = next_frame {
                        cursor = next_frame;
                    } else {
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "no complete frame after byte {after}; stream:\n{}",
            self.text()
        );
    }

    fn send(&self, text: &str) {
        let written = unsafe {
            libc::write(
                self.master,
                text.as_ptr() as *const libc::c_void,
                text.len(),
            )
        };
        assert_eq!(written, text.len() as libc::ssize_t, "write to pty");
    }

    fn resize(&self, rows: u16, cols: u16, pid: u32) {
        let window = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let changed = unsafe { libc::ioctl(self.master, libc::TIOCSWINSZ, &window) };
        assert_eq!(
            changed,
            0,
            "resize PTY: {}",
            std::io::Error::last_os_error()
        );
        // An openpty child need not be the slave's foreground process group.
        let signalled = unsafe { libc::kill(pid as libc::pid_t, libc::SIGWINCH) };
        assert_eq!(
            signalled,
            0,
            "send SIGWINCH: {}",
            std::io::Error::last_os_error()
        );
    }

    /// The slave has closed after the child exited, so the reader drains the
    /// remaining bytes before its final read reports EIO.
    fn finish(mut self) -> String {
        if let Some(reader) = self.reader.take() {
            reader.join().expect("pty reader");
        }
        self.text()
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        unsafe {
            libc::close(self.master);
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|part| part == needle)
}

/// Kill a child on assertion failure before dropping the pty and its reader.
struct ChildGuard(Child);

impl ChildGuard {
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + FRAME_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.0.try_wait().expect("try wait for child") {
                return status;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("interactive child did not exit");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn spawn_on_pty(slave: libc::c_int, fixture: &str, url: &str, extra_args: &[&str]) -> ChildGuard {
    let slave_in = unsafe { libc::dup(slave) };
    let slave_out = unsafe { libc::dup(slave) };
    unsafe {
        libc::close(slave);
    }
    ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_splash-monitor"))
            .args(["--interval", "3600", "--fixtures", fixture, "--url", url])
            .args(["--theme", "dark"])
            .args(extra_args)
            .env_remove("COLUMNS")
            .env_remove("LINES")
            .env_remove("TERM")
            .env_remove("NO_COLOR")
            .env_remove("SPLASH_HOST")
            .env_remove("SPLASH_PORT")
            .env_remove("SPLASH_API_KEY")
            .env_remove("SPLASH_GATEWAY_URL")
            .env_remove("SPLASH_GATEWAY_API_KEY")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .stdin(Stdio::from(unsafe { std::fs::File::from_raw_fd(slave_in) }))
            .stdout(Stdio::from(unsafe {
                std::fs::File::from_raw_fd(slave_out)
            }))
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn splash-monitor"),
    )
}

fn assert_contains(screen: &str, expected: &[&str]) {
    for item in expected {
        assert!(screen.contains(item), "missing {item:?} in:\n{screen}");
    }
}

fn assert_absent(screen: &str, unexpected: &[&str]) {
    for item in unexpected {
        assert!(!screen.contains(item), "unexpected {item:?} in:\n{screen}");
    }
}

fn assert_navigation(screen: &str, active: usize) {
    assert_contains(screen, &["1 Overview", "2 Engine", "3 Local", "q: quit"]);
    let tabs = ["[1 Overview]", "[2 Engine]", "[3 Local]"];
    assert_contains(screen, &[tabs[active]]);
    for (index, tab) in tabs.iter().enumerate() {
        if index != active {
            assert_absent(screen, &[*tab]);
        }
    }
}

fn page_after(pty: &Pty, mut after: usize, page: usize, marker: &str) -> ScreenFrame {
    let tabs = ["[1 Overview]", "[2 Engine]", "[3 Local]"];
    let deadline = Instant::now() + FRAME_TIMEOUT;
    while Instant::now() < deadline {
        let frame = pty.frame_after(after, 80, 24);
        after = frame.end;
        if frame.screen.contains(tabs[page]) && frame.screen.contains(marker) {
            return frame;
        }
    }
    panic!("page {page} did not appear; stream:\n{}", pty.text());
}

fn rate_after(screen: &str, label: &str) -> Option<f64> {
    screen.lines().find_map(|line| {
        line.split_once(label)?
            .1
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

fn sampled_overview(pty: &Pty, mut after: usize, marker: &str) -> ScreenFrame {
    let frames = if std::env::var_os("SPLASH_E2E_SCREENSHOTS").is_some() {
        4
    } else {
        1
    };
    let mut observed = 0;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    while Instant::now() < deadline {
        let frame = page_after(pty, after, 0, marker);
        after = frame.end;
        if rate_after(&frame.screen, "Decode interval ").is_some_and(|rate| rate > 0.0) {
            observed += 1;
            if observed == frames {
                return frame;
            }
        }
    }
    panic!("no positive sampled decode rate; stream:\n{}", pty.text());
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Extract one bordered panel, including only its own columns even when two
/// panels share a row. This checks both scope and the 80-column layout.
fn panel(screen: &str, title: &str) -> String {
    let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
    let (top, title_column) = screen
        .lines()
        .enumerate()
        .find_map(|(index, row)| {
            row.find(title)
                .map(|offset| (index, row[..offset].chars().count()))
        })
        .unwrap_or_else(|| panic!("missing panel {title:?} in:\n{screen}"));
    let left = rows[top][..title_column]
        .iter()
        .rposition(|ch| *ch == '┌')
        .unwrap_or_else(|| panic!("missing top-left border for {title:?}:\n{screen}"));
    let width = rows[top][left..]
        .iter()
        .position(|ch| *ch == '┐')
        .expect("top-right border")
        + 1;
    let bottom = (top + 1..rows.len())
        .find(|row| rows[*row].get(left) == Some(&'└'))
        .unwrap_or_else(|| panic!("missing bottom border for {title:?}:\n{screen}"));
    for row in &rows[top + 1..bottom] {
        assert_eq!(row.get(left), Some(&'│'), "left border: {screen}");
        assert_eq!(
            row.get(left + width - 1),
            Some(&'│'),
            "right border: {screen}"
        );
    }
    assert_eq!(
        rows[bottom].get(left + width - 1),
        Some(&'┘'),
        "bottom border: {screen}"
    );
    rows[top..=bottom]
        .iter()
        .map(|row| row.iter().skip(left).take(width).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn active_status() -> String {
    let mut status: Value = serde_json::from_str(common::BASE_STATUS).expect("status fixture");
    status["active_requests"] = json!([
        {
            "id": "prefill-1",
            "phase": "prefilling",
            "prompt_tokens": 8192,
            "prompt_processed": 4096,
            "generated_tokens": 0,
            "max_new_tokens": 512
        },
        {
            "id": "decode-1",
            "phase": "decoding",
            "prompt_tokens": 2048,
            "prompt_processed": 2048,
            "generated_tokens": 128,
            "max_new_tokens": 512
        }
    ]);
    status["scheduler"]["prefilling"] = json!(1);
    status["scheduler"]["decoding"] = json!(1);
    status["scheduler"]["queued"] = json!(3);
    status["weights"]["released"] = json!(false);
    status["metrics"]["decode_tokens_per_second"] = json!(112.7);
    serde_json::to_string(&status).expect("serialize active status")
}

fn multi_model_gateway() -> String {
    let mut stats: Value = serde_json::from_str(common::GATEWAY_STATS).expect("gateway fixture");
    let active = &mut stats["active_models"];
    active["total_active_requests"] = json!(7);
    active["total_waiting_requests"] = json!(5);
    active["models"] = json!([
        {
            "id": "Active-Q1",
            "active_requests": 3,
            "waiting_requests": 1,
            "waiting": ["wait-1"],
            "prefilling": ["prefill-1"],
            "generating": ["decode-1", "decode-2"]
        },
        {
            "id": "Other-Q3",
            "active_requests": 4,
            "waiting_requests": 4,
            "waiting": ["wait-2", "wait-3", "wait-4", "wait-5"],
            "prefilling": [],
            "generating": ["decode-3", "decode-4", "decode-5", "decode-6"]
        }
    ]);
    let models = stats["runtime_cache"]["models"]
        .as_array_mut()
        .expect("cache models");
    models[0]["id"] = json!("Cache-Q2");
    models.insert(
        0,
        json!({"id": "Memory-Q4", "cache_tier": "memory", "hits": 999}),
    );
    serde_json::to_string(&stats).expect("serialize gateway stats")
}

fn wait_for_csv_row(path: &Path) -> String {
    let deadline = Instant::now() + FRAME_TIMEOUT;
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path) {
            if text.lines().count() >= 2 {
                return text;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("no initial CSV row in {}", path.display());
}

/// Optional artifacts are built from the exact asserted ANSI frame, without
/// reconstructing or recoloring its contents.
fn export_screenshot(name: &str, frame: &ScreenFrame, cols: usize, rows: usize) {
    let Some(directory) = std::env::var_os("SPLASH_E2E_SCREENSHOTS") else {
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    assert!(
        directory.is_absolute(),
        "screenshot directory must be absolute"
    );
    std::fs::create_dir_all(&directory).expect("create screenshot directory");
    let output = directory.join(format!("{name}.png"));
    assert!(
        !output.exists(),
        "refusing to overwrite {}",
        output.display()
    );
    assert!(frame.raw.contains("\x1b[38;2;"), "frame has no color");

    let temp = common::TmpDir::new("pty-screenshot");
    let cast = temp.path().join("frame.cast");
    let gif = temp.path().join("frame.gif");
    let header = json!({
        "version": 2,
        "width": cols,
        "height": rows,
        "timestamp": 0,
        "env": {"TERM": "xterm-256color"}
    });
    // The app hides the cursor before emitting its first frame.
    let event = json!([0.0, "o", format!("\x1b[?25l{}", frame.raw)]);
    std::fs::write(&cast, format!("{header}\n{event}\n")).expect("write asciicast");
    let agg = Command::new("agg")
        .args(["--quiet", "--last-frame-duration", "0.2"])
        .arg(&cast)
        .arg(&gif)
        .output()
        .expect("run agg");
    assert!(
        agg.status.success(),
        "agg failed: {}",
        String::from_utf8_lossy(&agg.stderr)
    );
    let ffmpeg = Command::new("ffmpeg")
        .args(["-nostdin", "-n", "-loglevel", "error", "-i"])
        .arg(&gif)
        .args(["-frames:v", "1", "-update", "1"])
        .arg(&output)
        .output()
        .expect("run ffmpeg");
    assert!(
        ffmpeg.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&ffmpeg.stderr)
    );
}

#[test]
fn interactive_run_enters_the_alternate_screen_and_restores_on_quit() {
    let dir = common::TmpDir::new("pty");
    let fixture_sample =
        common::FIXTURE_SAMPLE.replace("\"cpu_package\": 79.0", "\"cpu_package\": 82.3");
    assert_ne!(fixture_sample, common::FIXTURE_SAMPLE);
    let fixture = common::write_fixture(dir.path(), "sample.json", &fixture_sample);
    let server = common::TestServer::start(common::BASE_STATUS);
    let fixture_path = fixture.to_str().expect("fixture path");

    let (pty, slave) = Pty::open(35, 110);
    let mut child = spawn_on_pty(slave, fixture_path, &server.url, &[]);
    let frame = pty.frame_after(0, 110, 35);
    assert_navigation(&frame.screen, 0);
    assert_contains(&frame.screen, &["STANDBY", "[SPLASH] INFERENCE"]);
    assert_absent(
        &frame.screen,
        &["[SPLASH] CACHE / KV SPILL", "[LOCAL] DISK I/O"],
    );
    // The streak only renders on the Local page (hardware panel), not on
    // Overview. Fixture cpu_package is 82.3°C, so the warning streak shows.
    pty.send("3");
    let local = pty.frame_after(frame.end, 110, 35);
    assert_navigation(&local.screen, 2);
    assert_contains(&local.screen, &["CPU 82.3°C - over 80°C for 0s"]);
    pty.send("q");
    let status = child.wait();
    let text = pty.finish();

    assert_eq!(status.code(), Some(0), "exit code for stream: {text}");
    assert_eq!(text.matches('\x07').count(), 1);
    assert!(text.contains("over 80°C for 0s"));
    assert!(text.contains("\x1b[?1049h"), "alternate screen not entered");
    assert!(
        text.contains("\x1b[?1049l"),
        "alternate screen not restored"
    );
    assert!(text.contains("\x1b[?25h"), "cursor not restored");
    let cursor_restored = text.find("\x1b[?25h").expect("cursor restore");
    let screen_restored = text.rfind("\x1b[?1049l").expect("screen restore");
    assert!(
        cursor_restored < screen_restored,
        "cursor must be restored before leaving the alternate screen"
    );
    assert_eq!(server.paths(), vec!["/status"]);
}

#[test]
fn stray_keys_keep_running_and_ctrl_c_exits_cleanly() {
    let dir = common::TmpDir::new("pty-signal");
    let fixture = common::write_fixture(dir.path(), "sample.json", common::FIXTURE_SAMPLE);
    let server = common::TestServer::start(common::BASE_STATUS);
    let fixture_path = fixture.to_str().expect("fixture path");

    let (pty, slave) = Pty::open(35, 110);
    let mut child = spawn_on_pty(slave, fixture_path, &server.url, &["--interval", "1"]);
    let frame = pty.frame_after(0, 110, 35);
    assert_navigation(&frame.screen, 0);
    assert_contains(&frame.screen, &["[SPLASH] INFERENCE"]);
    pty.send("\u{1b}[2~"); // Insert: a key that must not end the run.
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        child.0.try_wait().expect("try wait").is_none(),
        "a stray key ended the run"
    );

    // Ctrl-C on a pty delivers SIGINT; that must restore the terminal too.
    let pid = child.0.id() as libc::pid_t;
    unsafe {
        libc::kill(pid, libc::SIGINT);
    }
    let status = child.wait();
    let text = pty.finish();

    assert!(status.success(), "SIGINT exit: {text}");
    assert!(
        text.contains("\x1b[?1049l"),
        "alternate screen not restored"
    );
    assert!(text.contains("\x1b[?25h"), "cursor not restored");
    assert!(text.contains("q: quit"));
}

#[test]
fn direct_pages_switch_without_sampling_or_logging_again() {
    let dir = common::TmpDir::new("pty-direct-pages");
    let fixture = common::write_fixture(dir.path(), "sample.json", common::FIXTURE_SAMPLE);
    let server = common::TestServer::start(&active_status());
    let csv = dir.path().join("samples.csv");
    let (pty, slave) = Pty::open(24, 80);
    let mut child = spawn_on_pty(
        slave,
        fixture.to_str().expect("fixture path"),
        &server.url,
        &["--log", csv.to_str().expect("CSV path")],
    );

    let overview = pty.frame_after(0, 80, 24);
    assert_navigation(&overview.screen, 0);
    assert_contains(
        &overview.screen,
        &[
            "[SPLASH] INFERENCE",
            "Active 2 | Prefill 1 | Decode 1 | Queued 3",
        ],
    );
    assert_absent(
        &overview.screen,
        &["[SPLASH] CACHE / KV SPILL", "[LOCAL] DISK I/O"],
    );
    let initial_csv = wait_for_csv_row(&csv);
    assert_eq!(initial_csv.lines().count(), 2, "{initial_csv}");
    assert_eq!(server.paths(), vec!["/status"]);

    pty.send("2");
    let engine = pty.frame_after(overview.end, 80, 24);
    assert_navigation(&engine.screen, 1);
    assert_contains(&engine.screen, &["[SPLASH] CACHE / KV SPILL"]);
    assert_absent(&engine.screen, &["[LOCAL] DISK I/O"]);
    let cache = panel(&engine.screen, "[SPLASH] CACHE / KV SPILL");
    assert_contains(&cache, &["26.00", "32.00", "342"]);
    assert_contains(
        &format!("{}\n{}", overview.screen, engine.screen),
        &["p95", "131.1"],
    );

    pty.send("3");
    let local = pty.frame_after(engine.end, 80, 24);
    assert_navigation(&local.screen, 2);
    assert_contains(&local.screen, &["[LOCAL] DISK I/O", "disk3", "6.78"]);
    assert_contains(
        &panel(&local.screen, "[LOCAL] MEMORY"),
        &["Comp 3.00 | Wired 5.00 GiB"],
    );
    assert_absent(
        &local.screen,
        &["[SPLASH] CACHE / KV SPILL", "[SPLASH] INFERENCE"],
    );
    panel(&local.screen, "[LOCAL] DISK I/O");

    // Number keys and both directions of Tab, including wraparound, must each
    // produce a new page rather than matching a stale frame in the PTY stream.
    let mut end = local.end;
    for (key, page, expected, unexpected) in [
        ("1", 0, "[SPLASH] INFERENCE", "[LOCAL] DISK I/O"),
        ("\t", 1, "[SPLASH] CACHE / KV SPILL", "[LOCAL] DISK I/O"),
        ("\t", 2, "[LOCAL] DISK I/O", "[SPLASH] CACHE / KV SPILL"),
        ("\t", 0, "[SPLASH] INFERENCE", "[LOCAL] DISK I/O"),
        ("\x1b[Z", 2, "[LOCAL] DISK I/O", "[SPLASH] CACHE / KV SPILL"),
        ("\x1b[Z", 1, "[SPLASH] CACHE / KV SPILL", "[LOCAL] DISK I/O"),
        ("\x1b[Z", 0, "[SPLASH] INFERENCE", "[LOCAL] DISK I/O"),
    ] {
        pty.send(key);
        let frame = pty.frame_after(end, 80, 24);
        assert_navigation(&frame.screen, page);
        assert_contains(&frame.screen, &[expected]);
        assert_absent(&frame.screen, &[unexpected]);
        end = frame.end;
    }

    // Check both growth and shrinkage while preserving the selected page.
    // A resize must repaint, but is not another sampling or logging event.
    pty.resize(35, 110, child.0.id());
    let wide = pty.frame_after(end, 110, 35);
    assert_navigation(&wide.screen, 0);
    assert_contains(
        &wide.screen,
        &["[SPLASH] INFERENCE", "Decode history (tok/s)"],
    );
    pty.resize(24, 80, child.0.id());
    let small = pty.frame_after(wide.end, 80, 24);
    assert_navigation(&small.screen, 0);
    assert_contains(
        &small.screen,
        &[
            "[SPLASH] INFERENCE",
            "Active 2 | Prefill 1 | Decode 1 | Queued 3",
        ],
    );
    pty.send("q");
    let status = child.wait();
    let stream = pty.finish();
    assert!(status.success(), "quit failed: {stream}");
    assert_eq!(server.paths(), vec!["/status"], "navigation polled HTTP");
    assert_eq!(
        std::fs::read_to_string(&csv).expect("read CSV"),
        initial_csv,
        "navigation wrote extra CSV rows"
    );
}

#[test]
fn gateway_pages_keep_totals_and_model_scopes_separate() {
    let dir = common::TmpDir::new("pty-gateway-pages");
    let fixture = common::write_fixture(dir.path(), "sample.json", common::FIXTURE_SAMPLE);
    let engine = common::TestServer::start("not JSON");
    let gateway = common::TestServer::start(&multi_model_gateway());
    let (pty, slave) = Pty::open(24, 80);
    let mut child = spawn_on_pty(
        slave,
        fixture.to_str().expect("fixture path"),
        &engine.url,
        &["--gateway", &gateway.url],
    );

    let overview = pty.frame_after(0, 80, 24);
    assert_navigation(&overview.screen, 0);
    assert_contains(
        &overview.screen,
        &["[GATEWAY] INFERENCE", "Active 7 | Queued 5"],
    );
    assert_absent(
        &overview.screen,
        &[
            "Active-Q1",
            "Cache-Q2",
            "Other-Q3",
            "Memory-Q4",
            "Model:",
            "Model ID",
            "[GATEWAY] MODEL REQUESTS",
            "[GATEWAY] MODEL CACHE",
        ],
    );

    pty.send("2");
    let model_page = pty.frame_after(overview.end, 80, 24);
    assert_navigation(&model_page.screen, 1);
    assert_absent(&model_page.screen, &["[LOCAL] DISK I/O"]);
    let requests = panel(&model_page.screen, "[GATEWAY] MODEL REQUESTS");
    let cache = panel(&model_page.screen, "[GATEWAY] MODEL CACHE");
    assert_contains(&requests, &["Active-Q1", "Prefill 1", "Decode 2"]);
    assert_absent(&requests, &["Cache-Q2", "Other-Q3", "Memory-Q4"]);
    assert_contains(&cache, &["Cache-Q2", "162"]);
    assert_absent(&cache, &["Active-Q1", "Other-Q3", "Memory-Q4", "999"]);

    pty.send("q");
    let status = child.wait();
    let stream = pty.finish();
    assert!(status.success(), "quit failed: {stream}");
    assert_eq!(engine.paths(), vec!["/status"]);
    assert_eq!(gateway.paths(), vec!["/admin/api/stats"]);
}

#[test]
fn sampled_pages_preserve_history_and_capture_live_rates() {
    let direct_dir = common::TmpDir::new("pty-direct-sampled");
    let fixture = common::write_fixture(direct_dir.path(), "sample.json", common::FIXTURE_SAMPLE);
    let direct = common::TestServer::start(&active_status());
    let (pty, slave) = Pty::open(24, 80);
    let mut child = spawn_on_pty(
        slave,
        fixture.to_str().expect("fixture path"),
        &direct.url,
        &["--interval", "2"],
    );
    let initial = pty.frame_after(0, 80, 24);
    assert_navigation(&initial.screen, 0);
    let direct_stop = AtomicBool::new(false);
    let (overview, engine, local) = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut status: Value = serde_json::from_str(&active_status()).expect("active status");
            let mut sample: Value =
                serde_json::from_str(common::FIXTURE_SAMPLE).expect("sample fixture");
            let staged = fixture.with_extension("next");
            let mut tick = 0u64;
            while !direct_stop.load(Ordering::Relaxed) {
                tick += 1;
                status["metrics"]["decode_output_tokens"] = json!(900_000 + tick * 12);
                status["disk"]["read_bytes"] = json!(1_288_490_188 + tick * 1_048_576);
                status["disk"]["written_bytes"] = json!(536_870_912 + tick * 524_288);
                sample["volume"]["read_bytes"] = json!(104_857_600 + tick * 2_097_152);
                sample["volume"]["write_bytes"] = json!(20_971_520 + tick * 1_048_576);
                sample["swap_in_pages"] = json!(100 + tick * 2);
                sample["swap_out_pages"] = json!(200 + tick);
                std::fs::write(
                    &staged,
                    serde_json::to_vec(&sample).expect("serialize sample"),
                )
                .expect("write next sample");
                std::fs::rename(&staged, &fixture).expect("replace sample atomically");
                direct.set_body(&serde_json::to_string(&status).expect("serialize status"));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let _stop = StopOnDrop(&direct_stop);
        let overview = sampled_overview(&pty, initial.end, "[SPLASH] INFERENCE");
        assert_navigation(&overview.screen, 0);
        let graph = panel(&overview.screen, "Decode history (tok/s)");
        assert!(
            graph
                .chars()
                .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch)),
            "sampled history is missing:\n{graph}"
        );

        pty.send("2");
        let engine = page_after(&pty, overview.end, 1, "[SPLASH] CACHE / KV SPILL");
        assert_navigation(&engine.screen, 1);
        let cache = panel(&engine.screen, "[SPLASH] CACHE / KV SPILL");
        assert!(
            rate_after(&cache, "Read ").is_some_and(|rate| rate > 0.0),
            "sampled cache rate is missing:\n{cache}"
        );

        pty.send("3");
        let local = page_after(&pty, engine.end, 2, "[LOCAL] DISK I/O");
        assert_navigation(&local.screen, 2);
        let disk = panel(&local.screen, "[LOCAL] DISK I/O");
        assert!(
            rate_after(&disk, "Read ").is_some_and(|rate| rate > 0.0),
            "sampled disk rate is missing:\n{disk}"
        );

        pty.send("1");
        let resumed = page_after(&pty, local.end, 0, "[SPLASH] INFERENCE");
        let history = panel(&resumed.screen, "Decode history (tok/s)");
        assert!(
            history
                .chars()
                .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch)),
            "page switching lost decode history:\n{history}"
        );
        pty.send("q");
        let status = child.wait();
        assert!(status.success(), "sampled direct run did not quit");
        (overview, engine, local)
    });
    let _ = pty.finish();

    let gateway_dir = common::TmpDir::new("pty-gateway-sampled");
    let gateway_fixture =
        common::write_fixture(gateway_dir.path(), "sample.json", common::FIXTURE_SAMPLE);
    let unavailable = common::TestServer::start("not JSON");
    let gateway = common::TestServer::start(&multi_model_gateway());
    let (pty, slave) = Pty::open(24, 80);
    let mut child = spawn_on_pty(
        slave,
        gateway_fixture.to_str().expect("fixture path"),
        &unavailable.url,
        &["--interval", "2", "--gateway", &gateway.url],
    );
    let initial = pty.frame_after(0, 80, 24);
    assert_navigation(&initial.screen, 0);
    let gateway_stop = AtomicBool::new(false);
    let (gateway_overview, gateway_engine) = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut stats: Value =
                serde_json::from_str(&multi_model_gateway()).expect("gateway stats");
            let mut tick = 0u64;
            while !gateway_stop.load(Ordering::Relaxed) {
                tick += 1;
                stats["total_completion_tokens"] = json!(113_514 + tick * 12);
                gateway.set_body(&serde_json::to_string(&stats).expect("serialize gateway"));
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let _stop = StopOnDrop(&gateway_stop);
        let overview = sampled_overview(&pty, initial.end, "[GATEWAY] INFERENCE");
        assert_navigation(&overview.screen, 0);
        assert_contains(&overview.screen, &["Active 7 | Queued 5"]);
        assert_absent(&overview.screen, &["Active-Q1", "Cache-Q2", "Model:"]);

        pty.send("2");
        let engine = page_after(&pty, overview.end, 1, "[GATEWAY] MODEL CACHE");
        assert_navigation(&engine.screen, 1);
        assert_contains(
            &panel(&engine.screen, "[GATEWAY] MODEL REQUESTS"),
            &["Active-Q1", "Prefill 1", "Decode 2"],
        );
        assert_contains(
            &panel(&engine.screen, "[GATEWAY] MODEL CACHE"),
            &["Cache-Q2", "162"],
        );
        pty.send("q");
        let status = child.wait();
        assert!(status.success(), "sampled gateway run did not quit");
        (overview, engine)
    });
    let _ = pty.finish();

    export_screenshot("direct-overview", &overview, 80, 24);
    export_screenshot("direct-engine", &engine, 80, 24);
    export_screenshot("direct-local", &local, 80, 24);
    export_screenshot("gateway-overview", &gateway_overview, 80, 24);
    export_screenshot("gateway-engine", &gateway_engine, 80, 24);
}
