use std::sync::Arc;

use promise::Promise;
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::Proxy;

use crate::wayland::read_pipe_bytes_with_timeout;
use crate::{DragDataError, DragEventKind, DragOperation, DragOperations, MAX_DRAG_DATA_BYTES};

use super::WaylandConnection;

const MAX_MIME_TYPES: usize = 256;
const MAX_MIME_TYPE_LEN: usize = 255;
const NEGOTIATED_ACTIONS_SINCE: u32 = 3;

fn operation_to_action(operation: Option<DragOperation>) -> DndAction {
    match operation {
        Some(DragOperation::Copy) => DndAction::Copy,
        Some(DragOperation::Move) => DndAction::Move,
        None => DndAction::empty(),
    }
}

fn actions_to_operations(actions: DndAction) -> DragOperations {
    let ask = actions.contains(DndAction::Ask);
    DragOperations {
        copy: ask || actions.contains(DndAction::Copy),
        mov: ask || actions.contains(DndAction::Move),
    }
}

fn usable_mimes(offered: &[String]) -> Vec<String> {
    let mut mimes: Vec<String> = vec![];
    for mime in offered.iter().take(MAX_MIME_TYPES) {
        let usable = !mime.is_empty()
            && mime.len() <= MAX_MIME_TYPE_LEN
            && !mime.contains(char::is_control)
            && !mimes.contains(mime);
        if usable {
            mimes.push(mime.clone());
        }
    }
    mimes
}

pub(super) struct DragAndDropSession {
    window_id: usize,
    offer: DragOffer,
    mimes: Vec<String>,
    source_actions: DndAction,
    selected_action: DndAction,
    requested: (Option<DragOperation>, Vec<String>),
    sent_action: DndAction,
    position: (f64, f64),
    dropped: bool,
    alive: Arc<()>,
}

impl DragAndDropSession {
    pub(super) fn enter(window_id: usize, offer: DragOffer, x: f64, y: f64) -> Self {
        let source_actions = if offer.inner().version() < NEGOTIATED_ACTIONS_SINCE {
            DndAction::Copy
        } else {
            offer.source_actions
        };
        let mut session = Self {
            window_id,
            mimes: offer.with_mime_types(usable_mimes),
            source_actions,
            selected_action: offer.selected_action,
            requested: (None, vec![]),
            sent_action: DndAction::empty(),
            position: (x, y),
            dropped: false,
            alive: Arc::new(()),
            offer,
        };
        session.send_status();
        session.emit(DragEventKind::Motion);
        session
    }

    pub(super) fn is_dropped(&self) -> bool {
        self.dropped
    }

    pub(super) fn is_dropped_on(&self, window_id: usize) -> bool {
        self.dropped && self.window_id == window_id
    }

    pub(super) fn is_for(&self, offer: &DragOffer) -> bool {
        self.offer == *offer
    }

    pub(super) fn motion(&mut self, x: f64, y: f64) {
        if !self.dropped {
            self.position = (x, y);
            self.emit(DragEventKind::Motion);
        }
    }

    pub(super) fn leave(self) {
        self.emit(DragEventKind::Leave);
    }

    pub(super) fn drop_performed(&mut self) {
        if !self.dropped {
            self.dropped = true;
            self.emit(DragEventKind::Drop);
        }
    }

    pub(super) fn set_source_actions(&mut self, actions: DndAction) {
        self.source_actions = actions;
        if !self.dropped {
            self.send_status();
            self.emit(DragEventKind::Motion);
        }
    }

    pub(super) fn set_selected_action(&mut self, action: DndAction) {
        self.selected_action = action;
    }

    pub(super) fn set_status(
        &mut self,
        window_id: usize,
        operation: Option<DragOperation>,
        mimes: Vec<String>,
    ) {
        if !self.dropped && self.window_id == window_id {
            self.requested = (operation, mimes);
            self.send_status();
        }
    }

    fn send_status(&mut self) {
        let (operation, preferred) = &self.requested;
        let action = operation_to_action(*operation) & self.source_actions;
        let mime = preferred
            .iter()
            .find(|mime| self.mimes.contains(mime))
            .or_else(|| self.mimes.first())
            .filter(|_| !action.is_empty())
            .cloned();
        self.sent_action = if mime.is_some() {
            action
        } else {
            DndAction::empty()
        };
        self.offer.accept_mime_type(self.offer.serial, mime);
        self.offer.set_actions(self.sent_action, self.sent_action);
    }

    pub(super) fn read(&self, mime: String, mut promise: Promise<Vec<u8>>) {
        if !self.mimes.contains(&mime) {
            promise.err(DragDataError::NotFound.into());
            return;
        }
        match self.offer.receive(mime) {
            Ok(pipe) => {
                let alive = Arc::downgrade(&self.alive);
                std::thread::spawn(move || {
                    promise.result(read_pipe_bytes_with_timeout(pipe, |len| {
                        if alive.strong_count() == 0 {
                            return Err(DragDataError::NoDrop.into());
                        }
                        if len > MAX_DRAG_DATA_BYTES {
                            return Err(DragDataError::TooBig.into());
                        }
                        Ok(())
                    }));
                });
            }
            Err(err) => {
                log::error!("Unable to receive dropped data: {:#}", err);
                promise.err(DragDataError::Io.into());
            }
        }
    }

    pub(super) fn finish(self, operation: Option<DragOperation>) {
        let negotiated = self.dropped
            && !self.sent_action.is_empty()
            && self.selected_action == self.sent_action;
        if negotiated && operation_to_action(operation) == self.sent_action {
            self.offer.finish();
        }
        self.offer.destroy();
    }

    fn emit(&self, kind: DragEventKind) {
        let (position, mimes) = match kind {
            DragEventKind::Leave => ((0., 0.), vec![]),
            DragEventKind::Motion | DragEventKind::Drop => (self.position, self.mimes.clone()),
        };
        let allowed = actions_to_operations(self.source_actions);
        WaylandConnection::with_window_inner(self.window_id, move |inner| {
            inner.dispatch_drag(kind, position, mimes, allowed);
            Ok(())
        });
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn drag_actions() {
        let ops = |copy, mov| DragOperations { copy, mov };
        for (actions, expected) in [
            (DndAction::empty(), ops(false, false)),
            (DndAction::Copy, ops(true, false)),
            (DndAction::Move, ops(false, true)),
            (DndAction::Copy | DndAction::Move, ops(true, true)),
            (DndAction::Ask, ops(true, true)),
        ] {
            assert_eq!(actions_to_operations(actions), expected, "{:?}", actions);
        }
        for (operation, expected) in [
            (None, DndAction::empty()),
            (Some(DragOperation::Copy), DndAction::Copy),
            (Some(DragOperation::Move), DndAction::Move),
        ] {
            assert_eq!(operation_to_action(operation), expected, "{:?}", operation);
        }
    }
}
