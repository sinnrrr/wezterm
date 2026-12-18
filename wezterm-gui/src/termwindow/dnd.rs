use config::DroppedFileQuoting;
use mux::pane::PaneId;
use std::cell::Cell;
use std::rc::Rc;
use url::Url;
use wezterm_term::dnd::{DndAlert, DndError, DndHostEvent, DndOperation, DndOperations};
use window::{DragDataError, DragEvent, DragEventKind, DragOperation, DragOperations};

const LEGACY_MIMES: [&str; 6] = [
    "text/uri-list",
    "text/x-moz-url",
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
];

pub struct PaneRect {
    pub pane_id: PaneId,
    pub left: usize,
    pub top: usize,
    pub width: usize,
    pub height: usize,
}

pub fn pane_index_at(panes: &[PaneRect], column: usize, row: i64) -> Option<usize> {
    panes.iter().position(|pos| {
        row >= pos.top as i64
            && row <= (pos.top + pos.height) as i64
            && column >= pos.left
            && column <= pos.left + pos.width
    })
}

pub fn cell_in_pane(pane: &PaneRect, column: usize, row: i64) -> (i32, i32) {
    let x = column
        .saturating_sub(pane.left)
        .min(pane.width.saturating_sub(1));
    let y = (row - pane.top as i64).clamp(0, pane.height.saturating_sub(1) as i64);
    (x as i32, y as i32)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneHit {
    pub pane_id: PaneId,
    pub x: i32,
    pub y: i32,
    pub px: i32,
    pub py: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DndAction {
    SetStatus {
        operation: Option<DragOperation>,
        mimes: Vec<String>,
    },
    ReadForPane {
        pane_id: PaneId,
        serial: u32,
        mime: String,
    },
    ReadForPaste {
        pane_id: PaneId,
        mime: String,
    },
    Finish {
        operation: Option<DragOperation>,
    },
    AnswerPane {
        pane_id: PaneId,
        serial: u32,
        error: DndError,
    },
}

type Status = (Option<DragOperation>, Vec<String>);

fn drag_operation(op: DndOperation) -> DragOperation {
    match op {
        DndOperation::Copy => DragOperation::Copy,
        DndOperation::Move => DragOperation::Move,
    }
}

fn dnd_operations(ops: DragOperations) -> DndOperations {
    DndOperations {
        copy: ops.copy,
        mov: ops.mov,
    }
}

#[derive(Clone)]
pub struct DndTicket {
    current: Rc<Cell<u64>>,
    issued: u64,
}

impl DndTicket {
    pub fn is_current(&self) -> bool {
        self.current.get() == self.issued
    }
}

#[derive(Default)]
pub struct DndRouter {
    generation: Rc<Cell<u64>>,
    in_drag: bool,
    hover: Option<PaneId>,
    hover_is_protocol: bool,
    drop_pane: Option<PaneId>,
    last_status: Option<Status>,
}

impl DndRouter {
    pub fn on_drag(
        &mut self,
        ev: &DragEvent,
        hit: Option<PaneHit>,
        active: Option<PaneId>,
        deliver: &mut dyn FnMut(PaneId, DndHostEvent) -> bool,
    ) -> Vec<DndAction> {
        let is_drop = match ev.kind {
            DragEventKind::Leave => {
                self.in_drag = false;
                if self.drop_pane.is_none() {
                    if let (Some(pane), true) = (self.hover, self.hover_is_protocol) {
                        deliver(pane, DndHostEvent::Leave);
                    }
                    self.reset_hover();
                }
                return vec![];
            }
            DragEventKind::Motion => false,
            DragEventKind::Drop => true,
        };
        if !self.in_drag {
            self.bump_generation();
            self.in_drag = true;
        }
        if is_drop {
            self.bump_generation();
            self.in_drag = false;
        }
        self.drop_pane = None;

        let target = hit.map(|h| h.pane_id);
        let changed = target != self.hover;
        if changed {
            if let (Some(pane), true) = (self.hover, self.hover_is_protocol) {
                deliver(pane, DndHostEvent::Leave);
            }
            self.hover = target;
            self.hover_is_protocol = false;
            self.last_status = None;
        }

        let was_protocol = self.hover_is_protocol;
        let is_protocol = hit.map_or(false, |h| {
            let (x, y, px, py) = (h.x, h.y, h.px, h.py);
            let (allowed, mimes) = (dnd_operations(ev.allowed), ev.mimes.clone());
            deliver(
                h.pane_id,
                if is_drop {
                    DndHostEvent::Drop {
                        x,
                        y,
                        px,
                        py,
                        allowed,
                        mimes,
                    }
                } else {
                    DndHostEvent::Motion {
                        x,
                        y,
                        px,
                        py,
                        allowed,
                        mimes,
                    }
                },
            )
        });
        self.hover_is_protocol = is_protocol;
        if was_protocol && !is_protocol {
            if let Some(pane) = target {
                deliver(pane, DndHostEvent::Leave);
            }
        }

        if is_protocol {
            if is_drop {
                self.drop_pane = target;
                self.reset_hover();
                return vec![];
            }
            if changed || !was_protocol {
                return self.set_status((None, vec![]));
            }
            return vec![];
        }

        if is_drop {
            self.reset_hover();
            return match (legacy_mime(&ev.mimes), active) {
                (Some(mime), Some(pane_id)) => vec![DndAction::ReadForPaste {
                    pane_id,
                    mime: mime.to_string(),
                }],
                _ => vec![DndAction::Finish { operation: None }],
            };
        }

        let status = match legacy_mime(&ev.mimes) {
            Some(mime) => (Some(DragOperation::Copy), vec![mime.to_string()]),
            None => (None, vec![]),
        };
        if self.last_status.as_ref() == Some(&status) {
            return vec![];
        }
        self.set_status(status)
    }

    pub fn on_alert(&mut self, pane_id: PaneId, alert: DndAlert) -> Vec<DndAction> {
        match alert {
            DndAlert::Status { operation, mimes }
                if self.hover == Some(pane_id) && self.hover_is_protocol =>
            {
                self.set_status((operation.map(drag_operation), mimes))
            }
            DndAlert::ReadData { serial, mime } => {
                if self.drop_pane == Some(pane_id) {
                    vec![DndAction::ReadForPane {
                        pane_id,
                        serial,
                        mime,
                    }]
                } else {
                    vec![DndAction::AnswerPane {
                        pane_id,
                        serial,
                        error: DndError::Invalid,
                    }]
                }
            }
            DndAlert::Finish { operation } if self.drop_pane == Some(pane_id) => {
                self.drop_pane = None;
                vec![DndAction::Finish {
                    operation: operation.map(drag_operation),
                }]
            }
            _ => vec![],
        }
    }

    pub fn on_pane_removed(&mut self, pane_id: PaneId) -> Vec<DndAction> {
        if self.drop_pane == Some(pane_id) {
            self.drop_pane = None;
            return vec![DndAction::Finish { operation: None }];
        }
        if self.hover == Some(pane_id) {
            self.reset_hover();
        }
        vec![]
    }

    pub fn involves(&self, pane_id: PaneId) -> bool {
        self.hover == Some(pane_id) || self.drop_pane == Some(pane_id)
    }

    pub fn ticket(&self) -> DndTicket {
        DndTicket {
            current: self.generation.clone(),
            issued: self.generation.get(),
        }
    }

    fn bump_generation(&self) {
        self.generation.set(self.generation.get() + 1);
    }

    fn reset_hover(&mut self) {
        self.hover = None;
        self.hover_is_protocol = false;
        self.last_status = None;
    }

    fn set_status(&mut self, status: Status) -> Vec<DndAction> {
        self.last_status = Some(status.clone());
        vec![DndAction::SetStatus {
            operation: status.0,
            mimes: status.1,
        }]
    }
}

pub fn dnd_error(err: &anyhow::Error) -> DndError {
    match err.downcast_ref::<DragDataError>() {
        Some(DragDataError::NotFound) => DndError::NotFound,
        Some(DragDataError::TooBig) => DndError::TooBig,
        Some(DragDataError::NoDrop) => DndError::Invalid,
        Some(DragDataError::Io) | None => DndError::Io,
    }
}

pub fn legacy_mime(mimes: &[String]) -> Option<&str> {
    LEGACY_MIMES.iter().find_map(|wanted| {
        mimes
            .iter()
            .find(|m| m.eq_ignore_ascii_case(wanted))
            .map(String::as_str)
    })
}

pub fn legacy_paste_text(mime: &str, data: &[u8], quoting: DroppedFileQuoting) -> Option<String> {
    let kind = LEGACY_MIMES
        .iter()
        .position(|m| m.eq_ignore_ascii_case(mime))?;
    let items: Vec<String> = match kind {
        0 => String::from_utf8_lossy(data)
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .filter_map(|line| parse_url(line))
            .map(|url| match url.to_file_path() {
                Ok(path) if url.scheme() == "file" => {
                    folder_path(path.to_string_lossy().into_owned())
                }
                _ => url.to_string(),
            })
            .collect(),
        1 => decode_utf16_or_utf8(data)
            .lines()
            .step_by(2)
            .filter_map(parse_url)
            .map(|url| url.to_string())
            .collect(),
        _ => return Some(String::from_utf8_lossy(data).into_owned()),
    };
    if items.is_empty() {
        None
    } else {
        Some(quote_paths(items.iter(), quoting))
    }
}

#[cfg(target_os = "macos")]
fn folder_path(mut path: String) -> String {
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

#[cfg(not(target_os = "macos"))]
fn folder_path(path: String) -> String {
    path
}

pub fn quote_paths<S: AsRef<str>>(
    items: impl Iterator<Item = S>,
    quoting: DroppedFileQuoting,
) -> String {
    items
        .map(|s| quoting.escape(s.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
        + " "
}

fn parse_url(line: &str) -> Option<Url> {
    Url::parse(line)
        .map_err(|err| log::error!("Error parsing dropped line {line} as url: {err:#}"))
        .ok()
}

fn decode_utf16_or_utf8(raw: &[u8]) -> String {
    let little = match raw {
        [0xff, 0xfe, ..] => Some(true),
        [0xfe, 0xff, ..] => Some(false),
        [a, 0, ..] if *a != 0 => Some(true),
        [0, b, ..] if *b != 0 => Some(false),
        _ => None,
    };
    match little {
        Some(little) => {
            let units: Vec<u16> = raw
                .chunks_exact(2)
                .map(|c| {
                    let pair = [c[0], c[1]];
                    if little {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    }
                })
                .collect();
            String::from_utf16_lossy(&units)
                .trim_start_matches('\u{feff}')
                .to_string()
        }
        None => String::from_utf8_lossy(raw).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P1: PaneId = 1;
    const P2: PaneId = 2;
    const NOTE: &str = "text/plain";
    const LIST: &str = "text/uri-list";

    fn rect(pane_id: PaneId, left: usize, top: usize, width: usize, height: usize) -> PaneRect {
        PaneRect {
            pane_id,
            left,
            top,
            width,
            height,
        }
    }

    fn hit(pane_id: PaneId) -> Option<PaneHit> {
        Some(PaneHit {
            pane_id,
            x: 1,
            y: 2,
            px: 3,
            py: 4,
        })
    }

    fn mimes(list: &[&str]) -> Vec<String> {
        list.iter().map(|m| m.to_string()).collect()
    }

    fn status(op: bool, list: &[&str]) -> DndAction {
        let operation = op.then_some(DragOperation::Copy);
        DndAction::SetStatus {
            operation,
            mimes: mimes(list),
        }
    }

    fn drag(
        r: &mut DndRouter,
        kind: DragEventKind,
        at: Option<PaneId>,
        active: Option<PaneId>,
        list: &[&str],
        proto: &[PaneId],
    ) -> (Vec<DndAction>, Vec<(PaneId, DndHostEvent)>) {
        let ev = DragEvent {
            kind,
            coords: window::Point::new(0, 0),
            mimes: mimes(list),
            allowed: DragOperations {
                copy: true,
                mov: false,
            },
        };
        let mut calls = vec![];
        let mut deliver = |id, e| {
            calls.push((id, e));
            proto.contains(&id)
        };
        let actions = r.on_drag(&ev, at.and_then(hit), active, &mut deliver);
        (actions, calls)
    }

    #[test]
    fn pane_index_at_cases() {
        let single = [rect(1, 0, 0, 80, 24)];
        let split = [rect(1, 0, 0, 40, 24), rect(2, 41, 0, 39, 24)];
        let stacked = [rect(1, 0, 0, 80, 11), rect(2, 0, 12, 80, 12)];
        let cases: [(&[PaneRect], usize, i64, Option<usize>); 11] = [
            (&single, 0, 0, Some(0)),
            (&single, 80, 24, Some(0)),
            (&single, 81, 5, None),
            (&single, 5, 25, None),
            (&single, 5, -1, None),
            (&split, 10, 3, Some(0)),
            (&split, 40, 3, Some(0)),
            (&split, 41, 3, Some(1)),
            (&stacked, 3, 11, Some(0)),
            (&stacked, 3, 12, Some(1)),
            (&stacked, 3, 36, None),
        ];
        for (panes, column, row, want) in cases {
            assert_eq!(pane_index_at(panes, column, row), want, "{column},{row}");
        }
        let touching = [rect(1, 0, 0, 40, 24), rect(2, 40, 0, 40, 24)];
        assert_eq!(pane_index_at(&touching, 40, 3), Some(0));
    }

    #[test]
    fn cell_in_pane_cases() {
        let pane = rect(1, 41, 2, 39, 24);
        let cases = [
            (41, 2, (0, 0)),
            (50, 10, (9, 8)),
            (79, 25, (38, 23)),
            (80, 26, (38, 23)),
            (80, 2, (38, 0)),
        ];
        for (column, row, want) in cases {
            assert_eq!(cell_in_pane(&pane, column, row), want, "{column},{row}");
        }
    }

    #[test]
    fn router_hover_and_status() {
        let mut r = DndRouter::default();
        let m = Some(P1);
        let one = &[NOTE];
        let (a, c) = drag(&mut r, DragEventKind::Motion, m, m, one, &[P1]);
        assert_eq!((a, c.len()), (vec![status(false, &[])], 1));
        let (a, c) = drag(&mut r, DragEventKind::Motion, m, m, one, &[P1]);
        assert_eq!((a, c.len()), (vec![], 1));
        let (a, c) = drag(&mut r, DragEventKind::Motion, Some(P2), m, one, &[P1]);
        assert_eq!(
            (a, c[0].1.clone()),
            (vec![status(true, &[NOTE])], DndHostEvent::Leave)
        );
        let (a, _) = drag(&mut r, DragEventKind::Motion, Some(P2), m, one, &[P1]);
        assert_eq!(a, vec![]);
        let (a, c) = drag(&mut r, DragEventKind::Motion, m, m, one, &[P1]);
        assert_eq!((a, c.len()), (vec![status(false, &[])], 1));
        let (a, c) = drag(&mut r, DragEventKind::Motion, None, m, one, &[P1]);
        assert_eq!(
            (a, c[0].1.clone()),
            (vec![status(true, &[NOTE])], DndHostEvent::Leave)
        );
        drag(&mut r, DragEventKind::Motion, m, m, one, &[P1]);
        let (a, c) = drag(&mut r, DragEventKind::Motion, m, m, one, &[]);
        assert_eq!(
            (a, c.len(), c[1].1.clone()),
            (vec![status(true, &[NOTE])], 2, DndHostEvent::Leave)
        );
        for _ in 0..2 {
            let (a, _) = drag(&mut r, DragEventKind::Motion, Some(P2), m, one, &[]);
            assert_eq!(a, vec![status(true, &[NOTE])]);
            drag(&mut r, DragEventKind::Leave, None, m, one, &[]);
        }
    }

    #[test]
    fn router_protocol_drop() {
        let mut r = DndRouter::default();
        let m = Some(P1);
        let one = &[NOTE];
        drag(&mut r, DragEventKind::Motion, m, m, one, &[P1]);
        let st = DndAlert::Status {
            operation: Some(DndOperation::Move),
            mimes: mimes(one),
        };
        let moved = DndAction::SetStatus {
            operation: Some(DragOperation::Move),
            mimes: mimes(one),
        };
        assert_eq!(r.on_alert(P1, st.clone()), vec![moved]);
        assert_eq!(r.on_alert(P2, st), vec![]);
        assert_eq!((r.involves(P1), r.involves(P2)), (true, false));
        let (a, c) = drag(&mut r, DragEventKind::Drop, m, m, one, &[P1]);
        assert!(r.involves(P1));
        assert_eq!(
            (a, matches!(c[0].1, DndHostEvent::Drop { .. })),
            (vec![], true)
        );
        let (a, c) = drag(&mut r, DragEventKind::Leave, None, m, one, &[P1]);
        assert_eq!((a, c.len()), (vec![], 0));
        let read = |_| DndAlert::ReadData {
            serial: 7,
            mime: NOTE.into(),
        };
        let want = DndAction::ReadForPane {
            pane_id: P1,
            serial: 7,
            mime: NOTE.into(),
        };
        assert_eq!(r.on_alert(P1, read(P1)), vec![want]);
        let invalid = DndAction::AnswerPane {
            pane_id: P2,
            serial: 7,
            error: DndError::Invalid,
        };
        assert_eq!(r.on_alert(P2, read(P2)), vec![invalid]);
        let fin = DndAlert::Finish {
            operation: Some(DndOperation::Copy),
        };
        let done = DndAction::Finish {
            operation: Some(DragOperation::Copy),
        };
        assert_eq!(r.on_alert(P2, fin.clone()), vec![]);
        assert_eq!(r.on_alert(P1, fin.clone()), vec![done]);
        assert_eq!(r.on_alert(P1, fin), vec![]);
        assert!(!r.involves(P1));
        drag(&mut r, DragEventKind::Drop, m, m, one, &[P1]);
        let none = DndAction::Finish { operation: None };
        assert_eq!(r.on_pane_removed(P2), vec![]);
        assert_eq!(r.on_pane_removed(P1), vec![none]);

        let both = &[P1, P2];
        drag(&mut r, DragEventKind::Motion, m, m, one, both);
        let (a, c) = drag(&mut r, DragEventKind::Drop, Some(P2), m, one, both);
        let kinds = (c[0].0, c[0].1.clone(), c[1].0);
        assert_eq!((a, kinds), (vec![], (P1, DndHostEvent::Leave, P2)));
        assert!(matches!(c[1].1, DndHostEvent::Drop { .. }));
        assert!(r.involves(P2) && !r.involves(P1));

        drag(&mut r, DragEventKind::Motion, m, m, one, both);
        assert_eq!(r.on_pane_removed(P1), vec![]);
        assert!(!r.involves(P1));
        let (a, c) = drag(&mut r, DragEventKind::Leave, None, m, one, both);
        assert_eq!((a, c.len()), (vec![], 0));
        let (a, _) = drag(&mut r, DragEventKind::Motion, m, m, one, both);
        assert_eq!(a, vec![status(false, &[])]);
    }

    #[test]
    fn dnd_error_cases() {
        let cases = [
            (
                anyhow::Error::new(DragDataError::NotFound),
                DndError::NotFound,
            ),
            (anyhow::Error::new(DragDataError::TooBig), DndError::TooBig),
            (anyhow::Error::new(DragDataError::NoDrop), DndError::Invalid),
            (anyhow::Error::new(DragDataError::Io), DndError::Io),
            (anyhow::anyhow!("other"), DndError::Io),
        ];
        for (err, want) in cases {
            assert_eq!(dnd_error(&err), want, "{err}");
        }
    }

    #[test]
    fn router_legacy_drop() {
        let mut r = DndRouter::default();
        let (a, _) = drag(
            &mut r,
            DragEventKind::Drop,
            Some(P1),
            Some(P2),
            &[NOTE, LIST],
            &[],
        );
        let want = DndAction::ReadForPaste {
            pane_id: P2,
            mime: LIST.into(),
        };
        assert_eq!(a, vec![want]);
        let none = vec![DndAction::Finish { operation: None }];
        let (a, _) = drag(
            &mut r,
            DragEventKind::Drop,
            Some(P1),
            Some(P2),
            &["image/png"],
            &[],
        );
        assert_eq!(a, none);
        let (a, _) = drag(&mut r, DragEventKind::Drop, Some(P1), None, &[NOTE], &[]);
        assert_eq!(a, none);
    }

    #[test]
    fn router_stale_ticket() {
        let mut r = DndRouter::default();
        let (m, one) = (Some(P1), &[LIST]);
        drag(&mut r, DragEventKind::Motion, m, m, one, &[]);
        drag(&mut r, DragEventKind::Drop, m, m, one, &[]);
        let first = r.ticket();
        drag(&mut r, DragEventKind::Leave, None, m, one, &[]);
        assert!(first.is_current());
        drag(&mut r, DragEventKind::Motion, m, m, one, &[]);
        assert!(!first.is_current());
        drag(&mut r, DragEventKind::Drop, m, m, one, &[]);
        let second = r.ticket();
        drag(&mut r, DragEventKind::Drop, m, m, one, &[]);
        assert!(!second.is_current());
        let third = r.ticket();
        drag(&mut r, DragEventKind::Leave, None, m, one, &[]);
        drag(&mut r, DragEventKind::Motion, m, m, one, &[]);
        assert!(!third.is_current() && r.ticket().is_current());
    }

    #[test]
    fn legacy_mime_order() {
        let offered = mimes(&["STRING", NOTE, "text/x-moz-url", "image/png"]);
        assert_eq!(legacy_mime(&offered), Some("text/x-moz-url"));
        assert_eq!(legacy_mime(&mimes(&["image/png"])), None);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_paste_text_cases() {
        let utf16: Vec<u8> = "http://a.example/x y\nTitle\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let list = b"# comment\r\nfile:///tmp/a%20b.txt\r\n\r\nhttps://example.com/p\r\n";
        let (sp, px) = (DroppedFileQuoting::SpacesOnly, DroppedFileQuoting::Posix);
        let dir = if cfg!(target_os = "macos") {
            "/tmp/dir "
        } else {
            "/tmp/dir/ "
        };
        let cases: [(&str, &[u8], DroppedFileQuoting, Option<&str>); 10] = [
            (
                LIST,
                list,
                sp,
                Some("/tmp/a\\ b.txt https://example.com/p "),
            ),
            (
                LIST,
                list,
                px,
                Some("'/tmp/a b.txt' https://example.com/p "),
            ),
            (LIST, b"# only\n\n", sp, None),
            (
                "text/x-moz-url",
                &utf16,
                sp,
                Some("http://a.example/x%20y "),
            ),
            (NOTE, b"echo hi", px, Some("echo hi")),
            ("UTF8_STRING", "h\u{e9}".as_bytes(), sp, Some("h\u{e9}")),
            ("image/png", b"x", sp, None),
            (LIST, b"not a url", sp, None),
            (LIST, b"file:///tmp/dir/\n", sp, Some(dir)),
            (LIST, b"file:///\n", sp, Some("/ ")),
        ];
        for (mime, data, quoting, want) in cases {
            assert_eq!(
                legacy_paste_text(mime, data, quoting).as_deref(),
                want,
                "{mime}"
            );
        }
    }
}
