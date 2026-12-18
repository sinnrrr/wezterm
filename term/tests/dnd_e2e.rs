#![cfg(unix)]

use portable_pty::{
    Child, CommandBuilder, ExitStatus, MasterPty, NativePtySystem, PtySize, PtySystem,
};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use wezterm_term::color::ColorPalette;
use wezterm_term::dnd::{
    set_enabled, DndAlert, DndError, DndHostEvent, DndOperation, DndOperations,
};
use wezterm_term::{Alert, AlertHandler, Terminal, TerminalConfiguration, TerminalSize};

const WAIT: Duration = Duration::from_secs(30);
const QUERY: &str = r#"stty raw -echo min 0 time 20; printf '\033]72;t=q\033\\'; dd bs=1 count=10 of="$1" 2>/dev/null"#;
static SWITCH: Mutex<()> = Mutex::new(());

fn lock(enabled: bool) -> MutexGuard<'static, ()> {
    let guard = SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    set_enabled(enabled);
    guard
}

#[derive(Debug)]
struct Config;

impl TerminalConfiguration for Config {
    fn color_palette(&self) -> ColorPalette {
        ColorPalette::default()
    }
}

struct Forward(Sender<DndAlert>);

impl AlertHandler for Forward {
    fn alert(&mut self, alert: Alert) {
        if let Alert::Dnd(alert) = alert {
            self.0.send(alert).ok();
        }
    }
}

struct Host {
    term: Arc<Mutex<Terminal>>,
    alerts: Receiver<DndAlert>,
    seen: Vec<DndAlert>,
    log: Arc<Mutex<Vec<u8>>>,
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
}

fn pointer(mimes: &[&str]) -> (i32, i32, i32, i32, DndOperations, Vec<String>) {
    let allowed = DndOperations {
        copy: true,
        mov: true,
    };
    (
        3,
        2,
        35,
        50,
        allowed,
        mimes.iter().map(|m| m.to_string()).collect(),
    )
}

impl Drop for Host {
    fn drop(&mut self) {
        self.child.kill().ok();
    }
}

impl Host {
    fn start(program: &str, args: &[&str]) -> Host {
        let size = PtySize {
            rows: 25,
            cols: 80,
            pixel_width: 800,
            pixel_height: 500,
        };
        let pair = NativePtySystem::default().openpty(size).unwrap();
        let (tx, alerts) = channel();
        let terminal_size = TerminalSize {
            rows: 25,
            cols: 80,
            pixel_width: 800,
            pixel_height: 500,
            dpi: 0,
        };
        let writer = pair.master.take_writer().unwrap();
        let mut term = Terminal::new(terminal_size, Arc::new(Config), "WezTerm", "e2e", writer);
        term.set_notification_handler(Box::new(Forward(tx)));
        let (term, log) = (Arc::new(Mutex::new(term)), Arc::new(Mutex::new(vec![])));
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (t, l) = (term.clone(), log.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                l.lock().unwrap().extend_from_slice(&buf[..n]);
                t.lock().unwrap().advance_bytes(&buf[..n]);
            }
        });
        Host {
            term,
            alerts,
            seen: vec![],
            log,
            child,
            _master: pair.master,
        }
    }

    fn fail(&self, what: &str) -> ! {
        let log = String::from_utf8_lossy(&self.log.lock().unwrap()).into_owned();
        panic!("{what}\nalerts: {:#?}\nchild output: {log:?}", self.seen)
    }

    fn event(&self, ev: DndHostEvent) -> bool {
        self.term.lock().unwrap().dnd_event(ev)
    }

    fn next(&mut self) -> DndAlert {
        match self.alerts.recv_timeout(WAIT) {
            Ok(alert) => {
                self.seen.push(alert.clone());
                alert
            }
            Err(_) => self.fail("timed out waiting for an alert"),
        }
    }

    fn hover(&mut self, mimes: &[&str]) -> DndAlert {
        let (x, y, px, py, allowed, mimes) = pointer(mimes);
        let deadline = Instant::now() + WAIT;
        while !self.event(DndHostEvent::Motion {
            x,
            y,
            px,
            py,
            allowed,
            mimes: mimes.clone(),
        }) {
            if Instant::now() > deadline {
                self.fail(
                    "terminal never took the drag: program not registered, or treated as remote",
                )
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.next()
    }

    fn drop_onto(&mut self, mimes: &[&str], data: &[(&str, &[u8])]) {
        self.hover(mimes);
        let (x, y, px, py, allowed, mimes) = pointer(mimes);
        self.event(DndHostEvent::Drop {
            x,
            y,
            px,
            py,
            allowed,
            mimes,
        });
        while let DndAlert::ReadData { serial, mime } = self.next() {
            let bytes = data
                .iter()
                .find(|(m, _)| *m == mime)
                .map(|(_, b)| b.to_vec());
            let result = bytes.ok_or(DndError::NotFound);
            self.event(DndHostEvent::Data { serial, result });
        }
    }

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                self.fail("child did not exit")
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn assert_copied(&mut self) {
        let copy = Some(DndOperation::Copy);
        let ok = matches!(
            self.seen.as_slice(),
            [DndAlert::Status { operation: a, .. }, DndAlert::ReadData { .. }, DndAlert::Finish { operation: b }]
                if *a == copy && *b == copy
        );
        if !ok || !self.exit().success() {
            self.fail("expected Status copy, ReadData, Finish copy, then exit 0")
        }
    }
}

fn kitten(dest: &std::path::Path, extra: &[&str]) -> Host {
    let path = std::env::var("WEZTERM_DND_KITTEN")
        .expect("WEZTERM_DND_KITTEN must point at the kitten binary");
    let mut args = vec![
        "dnd",
        "--drop-anywhere",
        "copy",
        "--exit-on",
        "drop-finish",
        "--drop-dest",
        dest.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    Host::start(&path, &args)
}

fn ask() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let reply = dir.path().join("reply");
    let mut host = Host::start("sh", &["-c", QUERY, "sh", reply.to_str().unwrap()]);
    assert!(host.exit().success());
    std::fs::read(reply).unwrap()
}

struct Gate(Arc<Mutex<Vec<u8>>>);

impl Write for Gate {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bare_terminal(writer: impl Write + Send + 'static) -> Terminal {
    let size = TerminalSize {
        rows: 25,
        cols: 80,
        pixel_width: 800,
        pixel_height: 500,
        dpi: 0,
    };
    Terminal::new(size, Arc::new(Config), "WezTerm", "e2e", Box::new(writer))
}

fn motion(x: i32, mimes: Vec<String>) -> DndHostEvent {
    let (_, y, px, py, allowed, _) = pointer(&[]);
    DndHostEvent::Motion {
        x,
        y,
        px,
        py,
        allowed,
        mimes,
    }
}

#[test]
fn terminal_reset_unregisters_client() {
    let _guard = lock(true);
    let mut term = bare_terminal(std::io::sink());
    term.advance_bytes(b"\x1b]72;t=a\x1b\\");
    assert!(term.dnd_event(motion(3, vec!["text/plain".into()])));
    term.advance_bytes(b"\x1bc");
    assert!(!term.dnd_event(motion(4, vec!["text/plain".into()])));
}

#[test]
fn hover_replies_are_skipped_while_output_is_backed_up() {
    let _guard = lock(true);
    let received = Arc::new(Mutex::new(vec![]));
    let mut term = bare_terminal(Gate(received.clone()));
    term.advance_bytes(b"\x1b]72;t=a\x1b\\");
    let names: Vec<String> = (0..60)
        .map(|i| format!("text/{i:03}{}", "a".repeat(1000)))
        .collect();
    let blocked = received.lock().unwrap();
    for x in 1..=3 {
        assert!(term.dnd_event(motion(x, names.clone())));
    }
    drop(blocked);
    let count = || {
        let log = received.lock().unwrap();
        String::from_utf8_lossy(&log).matches("t=m:x=").count()
    };
    let deadline = Instant::now() + WAIT;
    while count() < 30 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(count(), 30);
}

#[test]
fn shell_support_query() {
    let _guard = lock(false);
    assert_eq!(ask(), b"");
    set_enabled(true);
    assert_eq!(ask(), b"\x1b]72;t=q\x1b\\");
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_uri_list_drop() {
    let _guard = lock(true);
    let (src, dest) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = src.path().join("a.txt");
    std::fs::write(&file, b"hello from the source\n").unwrap();
    let list = format!("file://{}\r\n", file.display());
    let mut host = kitten(dest.path(), &[]);
    host.drop_onto(&["text/uri-list"], &[("text/uri-list", list.as_bytes())]);
    host.assert_copied();
    assert_eq!(
        std::fs::read(dest.path().join("a.txt")).unwrap(),
        b"hello from the source\n"
    );
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_text_plain_drop() {
    let _guard = lock(true);
    let dest = tempfile::tempdir().unwrap();
    let out = dest.path().join("sub").join("saved.txt");
    let mut host = kitten(
        dest.path(),
        &[&format!("--drop=text/plain:{}", out.display())],
    );
    host.drop_onto(&["text/plain"], &[("text/plain", b"plain \xc3\xa9 text\n")]);
    host.assert_copied();
    assert_eq!(std::fs::read(out).unwrap(), b"plain \xc3\xa9 text\n");
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_binary_drop() {
    let _guard = lock(true);
    let dest = tempfile::tempdir().unwrap();
    let out = dest.path().join("blob.bin");
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let data: Vec<u8> = (0..1 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect();
    let mut host = kitten(
        dest.path(),
        &[&format!(
            "--drop=application/octet-stream:{}",
            out.display()
        )],
    );
    host.drop_onto(
        &["application/octet-stream"],
        &[("application/octet-stream", &data)],
    );
    host.assert_copied();
    assert_eq!(
        Sha256::digest(std::fs::read(out).unwrap()),
        Sha256::digest(&data)
    );
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_leave_cancels() {
    let _guard = lock(true);
    let dest = tempfile::tempdir().unwrap();
    let mut host = kitten(dest.path(), &[]);
    let status = host.hover(&["text/uri-list"]);
    assert!(
        matches!(
            status,
            DndAlert::Status {
                operation: Some(DndOperation::Copy),
                ..
            }
        ),
        "{:?}",
        status
    );
    assert!(host.event(DndHostEvent::Leave));
    let late = host.alerts.recv_timeout(Duration::from_secs(2));
    assert!(late.is_err(), "unexpected alert after leave: {:?}", late);
    assert_eq!(std::fs::read_dir(dest.path()).unwrap().count(), 0);
    host.child.kill().ok();
}
