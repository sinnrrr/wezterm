use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;
#[cfg(feature = "use_serde")]
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::convert::TryFrom;
use wezterm_escape_parser::dnd::KittyDnd;

pub use crate::terminalstate::dnd::{is_enabled, set_enabled};

pub const CHUNK_BYTES: usize = 3072;
pub const MAX_MIME_LIST_BYTES: usize = 65536;
pub const MAX_PENDING_REQUESTS: usize = 128;
pub const MAX_DROP_BYTES: usize = 64 * 1024 * 1024;
const TEXT_CHUNK_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
pub enum DndOperation {
    Copy,
    Move,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DndOperations {
    pub copy: bool,
    pub mov: bool,
}

impl DndOperations {
    fn bits(self) -> u32 {
        u32::from(self.copy) + 2 * u32::from(self.mov)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DndError {
    NotFound,
    PermissionDenied,
    Io,
    TooBig,
    Invalid,
}

impl DndError {
    fn name(self) -> &'static str {
        match self {
            Self::NotFound => "ENOENT",
            Self::PermissionDenied => "EPERM",
            Self::Io => "EIO",
            Self::TooBig => "EFBIG",
            Self::Invalid => "EINVAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DndHostEvent {
    Motion {
        x: i32,
        y: i32,
        px: i32,
        py: i32,
        allowed: DndOperations,
        mimes: Vec<String>,
    },
    Leave,
    Drop {
        x: i32,
        y: i32,
        px: i32,
        py: i32,
        allowed: DndOperations,
        mimes: Vec<String>,
    },
    Data {
        serial: u32,
        result: Result<Vec<u8>, DndError>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
pub enum DndAlert {
    Status {
        operation: Option<DndOperation>,
        mimes: Vec<String>,
    },
    ReadData {
        serial: u32,
        mime: String,
    },
    Finish {
        operation: Option<DndOperation>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DndOutput {
    Reply(KittyDnd),
    Alert(DndAlert),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Hovering,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pointer {
    x: i32,
    y: i32,
    px: i32,
    py: i32,
    allowed: DndOperations,
    mimes: Vec<String>,
}

#[derive(Debug)]
struct Chain {
    first: KittyDnd,
    payload: Vec<u8>,
    overflow: bool,
}

type Status = (Option<DndOperation>, Vec<String>);

#[derive(Debug, Default)]
pub struct DndState {
    local_machine_id: Option<String>,
    registered: bool,
    remote: bool,
    client_id: u32,
    chain: Option<Chain>,
    phase: Phase,
    pointer: Option<Pointer>,
    operation: Option<DndOperation>,
    accepted: Vec<String>,
    offered: Vec<String>,
    status: Status,
    index_list: Vec<String>,
    queue: VecDeque<usize>,
    in_flight: Option<u32>,
    serial: u32,
    served: usize,
}

fn operation(wire: u32) -> Option<DndOperation> {
    match wire {
        1 => Some(DndOperation::Copy),
        2 => Some(DndOperation::Move),
        _ => None,
    }
}

fn words(payload: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(payload)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn clean(mimes: Vec<String>) -> Vec<String> {
    let mut total = 0;
    mimes
        .into_iter()
        .filter(|m| !m.is_empty() && !m.chars().any(|c| c.is_whitespace() || c.is_control()))
        .take_while(|m| {
            total += m.len() + usize::from(total > 0);
            total <= MAX_MIME_LIST_BYTES
        })
        .collect()
}

fn text_pieces(list: &str) -> Vec<Vec<u8>> {
    let mut pieces: Vec<Vec<u8>> = vec![];
    let mut buf = [0u8; 4];
    for c in list.chars() {
        let bytes = c.encode_utf8(&mut buf).as_bytes();
        match pieces.last_mut() {
            Some(last) if last.len() + bytes.len() <= TEXT_CHUNK_BYTES => {
                last.extend_from_slice(bytes)
            }
            _ => pieces.push(bytes.to_vec()),
        }
    }
    pieces
}

fn push_pieces(
    out: &mut Vec<DndOutput>,
    base: &KittyDnd,
    pieces: impl ExactSizeIterator<Item = Vec<u8>>,
) {
    let count = pieces.len();
    out.extend(pieces.enumerate().map(|(i, payload)| {
        DndOutput::Reply(KittyDnd {
            payload,
            more: i + 1 < count,
            ..base.clone()
        })
    }));
}

impl DndState {
    pub fn new(local_machine_id: Option<String>) -> Self {
        Self {
            local_machine_id,
            ..Self::default()
        }
    }

    pub fn client_command(&mut self, mut cmd: KittyDnd, out: &mut Vec<DndOutput>) {
        let payload = std::mem::take(&mut cmd.payload);
        let more = cmd.more;
        let mut chain = self.chain.take().unwrap_or(Chain {
            first: cmd,
            payload: vec![],
            overflow: false,
        });
        if !chain.overflow {
            if chain.payload.len().saturating_add(payload.len()) > MAX_MIME_LIST_BYTES {
                chain.overflow = true;
                chain.payload = vec![];
            } else {
                chain.payload.extend_from_slice(&payload);
            }
        }
        if more {
            self.chain = Some(chain);
        } else {
            self.run(chain, out);
        }
    }

    pub fn host_event(&mut self, ev: DndHostEvent, out: &mut Vec<DndOutput>) -> bool {
        match ev {
            DndHostEvent::Motion {
                x,
                y,
                px,
                py,
                allowed,
                mimes,
            } => {
                let mimes = clean(mimes);
                self.motion(
                    Pointer {
                        x,
                        y,
                        px,
                        py,
                        allowed,
                        mimes,
                    },
                    out,
                )
            }
            DndHostEvent::Leave => self.leave(out),
            DndHostEvent::Drop {
                x,
                y,
                px,
                py,
                allowed,
                mimes,
            } => {
                let mimes = clean(mimes);
                self.drop_event(
                    Pointer {
                        x,
                        y,
                        px,
                        py,
                        allowed,
                        mimes,
                    },
                    out,
                )
            }
            DndHostEvent::Data { serial, result } => self.data(serial, result, out),
        }
    }

    pub fn reset(&mut self, out: &mut Vec<DndOutput>) {
        self.chain = None;
        self.unregister(out);
    }

    fn reply(&self, kind: char) -> KittyDnd {
        KittyDnd {
            kind: Some(kind),
            id: self.client_id,
            ..KittyDnd::default()
        }
    }

    fn error(&self, out: &mut Vec<DndOutput>, x: i32, y: i32, py: i32, name: &str) {
        out.push(DndOutput::Reply(KittyDnd {
            x,
            y,
            py,
            payload: name.as_bytes().to_vec(),
            ..self.reply('R')
        }));
    }

    fn takes_drops(&self) -> bool {
        self.registered && !self.remote
    }

    fn run(&mut self, chain: Chain, out: &mut Vec<DndOutput>) {
        let Chain {
            mut first,
            payload,
            overflow,
        } = chain;
        if overflow {
            if first.kind != Some('m') {
                return;
            }
            first.operation = 0;
        }
        first.payload = payload;
        match first.kind {
            Some('q') => out.push(DndOutput::Reply(KittyDnd {
                kind: Some('q'),
                id: first.id,
                ..KittyDnd::default()
            })),
            Some('a') => self.register(&first, out),
            Some('A') => self.unregister(out),
            Some('m') => self.accept(&first, out),
            Some('r') => self.request(&first, out),
            _ => {}
        }
    }

    fn register(&mut self, cmd: &KittyDnd, out: &mut Vec<DndOutput>) {
        match cmd.x {
            0 => {
                self.registered = true;
                self.remote = false;
                self.client_id = cmd.id;
            }
            1 => {
                let local = self.local_machine_id.as_deref().map(str::as_bytes);
                self.remote = !cmd.payload.is_empty() && local != Some(cmd.payload.as_slice());
                if self.remote {
                    self.abort(out);
                }
            }
            _ => {}
        }
    }

    fn unregister(&mut self, out: &mut Vec<DndOutput>) {
        self.abort(out);
        self.registered = false;
        self.remote = false;
        self.client_id = 0;
    }

    fn abort(&mut self, out: &mut Vec<DndOutput>) {
        match self.phase {
            Phase::Dropped => out.push(DndOutput::Alert(DndAlert::Finish { operation: None })),
            Phase::Hovering => out.push(DndOutput::Alert(DndAlert::Status {
                operation: None,
                mimes: vec![],
            })),
            Phase::Idle => {}
        }
        self.reset_drop();
    }

    fn reset_drop(&mut self) {
        self.phase = Phase::Idle;
        self.pointer = None;
        self.operation = None;
        self.accepted.clear();
        self.offered.clear();
        self.status = Status::default();
        self.index_list.clear();
        self.queue.clear();
        self.in_flight = None;
        self.served = 0;
    }

    fn effective(&self) -> Status {
        let Some(op) = self.operation else {
            return Status::default();
        };
        let mimes: Vec<String> = if self.accepted.is_empty() {
            self.offered.clone()
        } else {
            let offered: HashSet<&str> = self.offered.iter().map(String::as_str).collect();
            let mut seen = HashSet::new();
            self.accepted
                .iter()
                .filter(|m| offered.contains(m.as_str()) && seen.insert(m.as_str()))
                .cloned()
                .collect()
        };
        if mimes.is_empty() {
            Status::default()
        } else {
            (Some(op), mimes)
        }
    }

    fn refresh_status(&mut self, out: &mut Vec<DndOutput>) {
        if self.phase != Phase::Hovering {
            return;
        }
        let status = self.effective();
        if status != self.status {
            out.push(DndOutput::Alert(DndAlert::Status {
                operation: status.0,
                mimes: status.1.clone(),
            }));
            self.status = status;
        }
    }

    fn accept(&mut self, cmd: &KittyDnd, out: &mut Vec<DndOutput>) {
        self.operation = operation(cmd.operation);
        self.accepted = words(&cmd.payload);
        self.refresh_status(out);
    }

    fn request(&mut self, cmd: &KittyDnd, out: &mut Vec<DndOutput>) {
        let dropped = self.phase == Phase::Dropped;
        let (x, y, py) = (cmd.x, cmd.y, cmd.py);
        if x == 0 && y == 0 && py != 0 {
            return;
        }
        if y != 0 || py != 0 {
            let name = if dropped { "EINVAL" } else { "EPERM" };
            return self.error(out, x, y, py, name);
        }
        if x == 0 {
            if dropped {
                out.push(DndOutput::Alert(DndAlert::Finish {
                    operation: operation(cmd.operation),
                }));
                self.reset_drop();
            }
            return;
        }
        if !dropped {
            return self.error(out, x, y, py, "EPERM");
        }
        let Some(index) = usize::try_from(x)
            .ok()
            .filter(|i| (1..=self.index_list.len()).contains(i))
        else {
            return self.error(out, x, y, py, "ENOENT");
        };
        if self.queue.len() >= MAX_PENDING_REQUESTS {
            self.error(out, x, y, py, "EMFILE");
            out.push(DndOutput::Alert(DndAlert::Finish { operation: None }));
            self.reset_drop();
            return;
        }
        self.queue.push_back(index);
        self.start_next(out);
    }

    fn start_next(&mut self, out: &mut Vec<DndOutput>) {
        if self.phase != Phase::Dropped || self.in_flight.is_some() {
            return;
        }
        while let Some(index) = self.queue.front().copied() {
            if self.served >= MAX_DROP_BYTES {
                self.queue.pop_front();
                let x = i32::try_from(index).unwrap_or(i32::MAX);
                self.error(out, x, 0, 0, DndError::TooBig.name());
                continue;
            }
            let mime = index
                .checked_sub(1)
                .and_then(|index| self.index_list.get(index))
                .cloned();
            if let Some(mime) = mime {
                self.serial = self.serial.wrapping_add(1);
                self.in_flight = Some(self.serial);
                out.push(DndOutput::Alert(DndAlert::ReadData {
                    serial: self.serial,
                    mime,
                }));
            }
            return;
        }
    }

    fn emit_pointer(&self, out: &mut Vec<DndOutput>, kind: char, p: &Pointer) {
        let base = KittyDnd {
            x: p.x,
            y: p.y,
            px: p.px,
            py: p.py,
            operation: p.allowed.bits(),
            ..self.reply(kind)
        };
        let mut pieces = text_pieces(&p.mimes.join(" "));
        if pieces.is_empty() {
            pieces.push(vec![]);
        }
        push_pieces(out, &base, pieces.into_iter());
    }

    fn motion(&mut self, p: Pointer, out: &mut Vec<DndOutput>) -> bool {
        if !self.takes_drops() {
            return false;
        }
        if self.phase != Phase::Hovering {
            self.reset_drop();
            self.phase = Phase::Hovering;
        }
        if self.pointer.as_ref() != Some(&p) {
            self.offered = p.mimes.clone();
            self.emit_pointer(out, 'm', &p);
            self.pointer = Some(p);
            self.refresh_status(out);
        }
        true
    }

    fn leave(&mut self, out: &mut Vec<DndOutput>) -> bool {
        if self.phase != Phase::Hovering {
            return false;
        }
        out.push(DndOutput::Reply(KittyDnd {
            x: -1,
            y: -1,
            ..self.reply('m')
        }));
        self.reset_drop();
        true
    }

    fn drop_event(&mut self, p: Pointer, out: &mut Vec<DndOutput>) -> bool {
        if !self.takes_drops() {
            return false;
        }
        self.offered = p.mimes.clone();
        if self.phase != Phase::Hovering || self.effective().0.is_none() {
            self.leave(out);
            self.reset_drop();
            out.push(DndOutput::Alert(DndAlert::Finish { operation: None }));
            return true;
        }
        self.phase = Phase::Dropped;
        self.index_list = p.mimes.clone();
        self.emit_pointer(out, 'M', &p);
        true
    }

    fn data(
        &mut self,
        serial: u32,
        result: Result<Vec<u8>, DndError>,
        out: &mut Vec<DndOutput>,
    ) -> bool {
        if self.phase != Phase::Dropped || self.in_flight != Some(serial) {
            return false;
        }
        self.in_flight = None;
        let Some(index) = self.queue.pop_front() else {
            return false;
        };
        let x = i32::try_from(index).unwrap_or(i32::MAX);
        match result {
            Ok(bytes) if self.served.saturating_add(bytes.len()) > MAX_DROP_BYTES => {
                self.served = self.served.saturating_add(bytes.len());
                self.error(out, x, 0, 0, DndError::TooBig.name())
            }
            Ok(bytes) => {
                self.served = self.served.saturating_add(bytes.len());
                let base = KittyDnd {
                    x,
                    ..self.reply('r')
                };
                let pieces = bytes
                    .chunks(CHUNK_BYTES)
                    .map(|chunk| STANDARD_NO_PAD.encode(chunk).into_bytes());
                push_pieces(out, &base, pieces);
                out.push(DndOutput::Reply(base));
            }
            Err(e) => self.error(out, x, 0, 0, e.name()),
        }
        self.start_next(out);
        true
    }
}
