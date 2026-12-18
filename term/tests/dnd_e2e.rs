#![cfg(unix)]

use portable_pty::{
    Child, CommandBuilder, ExitStatus, MasterPty, NativePtySystem, PtySize, PtySystem,
};
use std::io::{Read, Write};
use std::path::Path;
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

fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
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

fn terminal(writer: impl Write + Send + 'static) -> Terminal {
    let size = TerminalSize::default();
    Terminal::new(size, Arc::new(Config), "WezTerm", "e2e", Box::new(writer))
}

fn pointer(drop: bool, x: i32, mimes: impl IntoIterator<Item = impl ToString>) -> DndHostEvent {
    let allowed = DndOperations {
        copy: true,
        mov: true,
    };
    let mimes = mimes.into_iter().map(|m| m.to_string()).collect();
    if drop {
        DndHostEvent::Drop {
            x,
            y: 2,
            px: 35,
            py: 50,
            allowed,
            mimes,
        }
    } else {
        DndHostEvent::Motion {
            x,
            y: 2,
            px: 35,
            py: 50,
            allowed,
            mimes,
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

impl Drop for Host {
    fn drop(&mut self) {
        self.child.kill().ok();
    }
}

impl Host {
    fn start(program: &str, args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> Host {
        let pair = NativePtySystem::default()
            .openpty(PtySize::default())
            .unwrap();
        let (tx, alerts) = channel();
        let mut term = terminal(pair.master.take_writer().unwrap());
        term.set_notification_handler(Box::new(Forward(tx)));
        let term = Arc::new(Mutex::new(term));
        let log = Arc::new(Mutex::new(vec![]));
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

    fn event(&self, event: DndHostEvent) -> bool {
        self.term.lock().unwrap().dnd_event(event)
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

    fn hover(&mut self, mime: &str) -> DndAlert {
        if !wait_for(|| self.event(pointer(false, 3, [mime]))) {
            self.fail("terminal never took the drag: program not registered, or treated as remote")
        }
        self.next()
    }

    fn drop_onto(&mut self, mime: &str, data: &[u8]) {
        self.hover(mime);
        self.event(pointer(true, 3, [mime]));
        while let DndAlert::ReadData { serial, mime: got } = self.next() {
            let result = if got == mime {
                Ok(data.to_vec())
            } else {
                Err(DndError::NotFound)
            };
            self.event(DndHostEvent::Data { serial, result });
        }
    }

    fn exit(&mut self) -> ExitStatus {
        let mut status = None;
        if !wait_for(|| {
            status = self.child.try_wait().unwrap();
            status.is_some()
        }) {
            self.fail("child did not exit")
        }
        status.unwrap()
    }

    fn assert_copied(&mut self) {
        let ok = matches!(
            self.seen.as_slice(),
            [
                DndAlert::Status {
                    operation: Some(DndOperation::Copy),
                    ..
                },
                DndAlert::ReadData { .. },
                DndAlert::Finish {
                    operation: Some(DndOperation::Copy)
                },
            ]
        );
        if !ok || !self.exit().success() {
            self.fail("expected Status copy, ReadData, Finish copy, then exit 0")
        }
    }
}

fn kitten(dest: &Path, save: Option<String>) -> Host {
    let program = std::env::var("WEZTERM_DND_KITTEN")
        .expect("WEZTERM_DND_KITTEN must point at the kitten binary");
    let mut args = ["dnd", "--drop-anywhere", "copy", "--exit-on", "drop-finish"]
        .map(String::from)
        .to_vec();
    args.extend(["--drop-dest".to_string(), dest.display().to_string()]);
    args.extend(save);
    Host::start(&program, args)
}

fn ask() -> Vec<u8> {
    let reply = tempfile::NamedTempFile::new().unwrap();
    let args = ["-c", QUERY, "sh", reply.path().to_str().unwrap()];
    assert!(Host::start("sh", args).exit().success());
    std::fs::read(reply.path()).unwrap()
}

#[test]
fn terminal_reset_unregisters_client() {
    let _guard = lock(true);
    let mut term = terminal(std::io::sink());
    term.advance_bytes(b"\x1b]72;t=a\x1b\\");
    assert!(term.dnd_event(pointer(false, 3, ["text/plain"])));
    term.advance_bytes(b"\x1bc");
    assert!(!term.dnd_event(pointer(false, 4, ["text/plain"])));
}

#[test]
fn hover_replies_are_skipped_while_output_is_backed_up() {
    let _guard = lock(true);
    let received = Arc::new(Mutex::new(vec![]));
    let mut term = terminal(Gate(received.clone()));
    term.advance_bytes(b"\x1b]72;t=a\x1b\\");
    let names: Vec<String> = (0..60)
        .map(|i| format!("text/{i:03}{}", "a".repeat(1000)))
        .collect();
    let blocked = received.lock().unwrap();
    for x in 1..=3 {
        assert!(term.dnd_event(pointer(false, x, names.clone())));
    }
    drop(blocked);
    let count = || {
        let log = received.lock().unwrap();
        String::from_utf8_lossy(&log).matches("t=m:x=").count()
    };
    wait_for(|| count() >= 30);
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

fn kitten_drop(mime: &str, data: &[u8], save_as: Option<&str>) -> tempfile::TempDir {
    let _guard = lock(true);
    let dest = tempfile::tempdir().unwrap();
    let save = save_as.map(|name| format!("--drop={mime}:{}", dest.path().join(name).display()));
    let mut host = kitten(dest.path(), save);
    host.drop_onto(mime, data);
    host.assert_copied();
    dest
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_uri_list_drop() {
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("a.txt");
    std::fs::write(&file, b"hello from the source\n").unwrap();
    let list = format!("file://{}\r\n", file.display());
    let dest = kitten_drop("text/uri-list", list.as_bytes(), None);
    let copied = std::fs::read(dest.path().join("a.txt")).unwrap();
    assert_eq!(copied, b"hello from the source\n");
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_text_plain_drop() {
    let text = b"plain \xc3\xa9 text\n";
    let dest = kitten_drop("text/plain", text, Some("sub/saved.txt"));
    assert_eq!(
        std::fs::read(dest.path().join("sub/saved.txt")).unwrap(),
        text
    );
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_binary_drop() {
    let data: Vec<u8> = (0..1u32 << 20)
        .map(|i| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8)
        .collect();
    let dest = kitten_drop("application/octet-stream", &data, Some("blob.bin"));
    let copied = std::fs::read(dest.path().join("blob.bin")).unwrap();
    assert!(copied == data, "dropped bytes differ");
}

#[test]
#[ignore = "needs kitten binary"]
fn kitten_leave_cancels() {
    let _guard = lock(true);
    let dest = tempfile::tempdir().unwrap();
    let mut host = kitten(dest.path(), None);
    let status = host.hover("text/uri-list");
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
}
