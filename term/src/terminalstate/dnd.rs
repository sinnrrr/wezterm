use crate::dnd::{DndHostEvent, DndOutput, DndState};
use crate::{Alert, TerminalState};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use wezterm_escape_parser::dnd::KittyDnd;
use wezterm_escape_parser::OperatingSystemCommand;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

const MACHINE_ID_SALT: &[u8] = b"tty-dnd-protocol-machine-id";

fn local_machine_id() -> Option<String> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| {
        let raw = machine_uid::get().ok()?;
        let raw = raw.trim_end();
        if raw.is_empty() {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(MACHINE_ID_SALT).ok()?;
        mac.update(raw.as_bytes());
        Some(format!("1:{}", hex::encode(mac.finalize().into_bytes())))
    })
    .clone()
}

pub(crate) fn new_state() -> DndState {
    DndState::new(local_machine_id())
}

impl TerminalState {
    pub(crate) fn dnd_client_command(&mut self, cmd: KittyDnd) {
        if !is_enabled() {
            if self.config.log_unknown_escape_sequences() {
                log::warn!("Unhandled OSC 72 {}", cmd);
            }
            return;
        }
        let mut out = vec![];
        self.dnd.client_command(cmd, &mut out);
        self.dnd_dispatch(out);
    }

    pub(crate) fn dnd_reset(&mut self) {
        let mut out = vec![];
        self.dnd.reset(&mut out);
        self.dnd_dispatch(out);
    }

    pub fn dnd_event(&mut self, ev: DndHostEvent) -> bool {
        if !is_enabled() {
            return false;
        }
        let mut out = vec![];
        let consumed = self.dnd.host_event(ev, &mut out);
        self.dnd_dispatch(out);
        consumed
    }

    fn dnd_dispatch(&mut self, out: Vec<DndOutput>) {
        let mut replied = false;
        for output in out {
            match output {
                DndOutput::Reply(reply) => {
                    write!(self.writer, "{}", OperatingSystemCommand::KittyDnd(reply)).ok();
                    replied = true;
                }
                DndOutput::Alert(alert) => {
                    if let Some(handler) = self.alert_handler.as_mut() {
                        handler.alert(Alert::Dnd(alert));
                    }
                }
            }
        }
        if replied {
            self.writer.flush().ok();
        }
    }
}
