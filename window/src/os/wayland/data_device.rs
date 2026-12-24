use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler;
use smithay_client_toolkit::data_device_manager::WritePipe;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_surface::WlSurface;

use crate::wayland::SurfaceUserData;

use super::copy_and_paste::write_selection_to_pipe;
use super::drag_and_drop::{emit, from_action};
use super::state::WaylandState;
use crate::{DndEvent, Point};

pub(super) const TEXT_MIME_TYPE: &str = "text/plain;charset=utf-8";

impl DataDeviceHandler for WaylandState {
    fn enter(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        data_device: &WlDataDevice,
        _x: f64,
        _y: f64,
        _surface: &WlSurface,
    ) {
        let Some(offer) = self.current_drag_offer(data_device) else {
            return;
        };
        // Skip the event if not for a top-level surface
        let Some(window_id) = SurfaceUserData::try_from_wl(&offer.surface).map(|u| u.window_id)
        else {
            return;
        };
        let mut dnd = self.dnd.borrow_mut();
        // the toolkit has already destroyed any previous offer
        dnd.dropped = None;
        dnd.hover = Some((window_id, offer.clone()));
        drop(dnd);
        emit_motion(window_id, &offer);
    }

    fn leave(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        _data_device: &WlDataDevice,
    ) {
        if let Some((window_id, offer)) = self.dnd.borrow_mut().hover.take() {
            offer.destroy();
            emit(window_id, DndEvent::Leave);
        }
    }

    fn motion(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        data_device: &WlDataDevice,
        _x: f64,
        _y: f64,
    ) {
        let Some(offer) = self.current_drag_offer(data_device) else {
            return;
        };
        let mut dnd = self.dnd.borrow_mut();
        if let Some((window_id, hover)) = dnd.hover.as_mut() {
            *hover = offer.clone();
            emit_motion(*window_id, &offer);
        }
    }

    fn selection(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        let offer = match self.data_device {
            Some(ref dv) if dv.inner() == data_device => dv.data().selection_offer(),
            _ => {
                return;
            }
        };
        if let Some(offer) = offer {
            if !offer.with_mime_types(|mime_types| mime_types.iter().any(|s| s == TEXT_MIME_TYPE)) {
                return;
            }
            // The compositor sends the selection event once per client.
            // ref: https://github.com/wezterm/wezterm/issues/6685
            self.copy_paste_offer
                .lock()
                .unwrap()
                .confirm_selection(offer);
        }
    }

    fn drop_performed(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        let offer = self.current_drag_offer(data_device);
        let mut dnd = self.dnd.borrow_mut();
        let Some((window_id, hover)) = dnd.hover.take() else {
            log::warn!("DnD: in drop_performed but no session active");
            return;
        };
        let offer = offer.unwrap_or(hover);
        let event = DndEvent::Drop {
            coords: offer_coords(&offer),
            mimes: offer_mimes(&offer),
            ops: from_action(offer.source_actions),
        };
        dnd.dropped = Some((window_id, offer));
        emit(window_id, event);
    }
}

impl WaylandState {
    fn current_drag_offer(&self, data_device: &WlDataDevice) -> Option<DragOffer> {
        match self.data_device {
            Some(ref dv) if dv.inner() == data_device => dv.data().drag_offer(),
            _ => None,
        }
    }
}

/// Surface coordinates; the window scales them to pixels
fn offer_coords(offer: &DragOffer) -> Point {
    Point::new(offer.x as isize, offer.y as isize)
}

fn offer_mimes(offer: &DragOffer) -> Vec<String> {
    offer.with_mime_types(|mimes| mimes.to_vec())
}

fn emit_motion(window_id: usize, offer: &DragOffer) {
    emit(
        window_id,
        DndEvent::Motion {
            coords: offer_coords(offer),
            mimes: offer_mimes(offer),
            ops: from_action(offer.source_actions),
        },
    );
}

impl DataOfferHandler for WaylandState {
    // Ignore drag and drop events
    fn source_actions(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        _offer: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _actions: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }

    fn selected_action(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        _offer: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _actions: wayland_client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl WaylandState {
    fn drag_source(&self, source: &WlDataSource) -> Option<usize> {
        let dnd = self.dnd.borrow();
        dnd.source
            .as_ref()
            .filter(|s| s.is(source))
            .map(|s| s.window_id)
    }

    fn finish_drag(&mut self, source: &WlDataSource, cancelled: bool) -> bool {
        let Some(window_id) = self.drag_source(source) else {
            return false;
        };
        let op = self.dnd.borrow_mut().source.take().map_or(0, |s| s.op);
        emit(window_id, DndEvent::SourceFinished { cancelled, op });
        true
    }
}

impl DataSourceHandler for WaylandState {
    fn accept_mime(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
        mime: Option<String>,
    ) {
        if let Some(window_id) = self.drag_source(source) {
            emit(window_id, DndEvent::SourceTarget(mime));
        }
    }

    fn send_request(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        fd: WritePipe,
    ) {
        if self.drag_source(source).is_some() {
            if let Some(drag) = self.dnd.borrow_mut().source.as_mut() {
                drag.send(mime, fd);
            }
            return;
        }

        if mime != TEXT_MIME_TYPE {
            return;
        }

        if let Some((cp_source, data)) = &self.copy_paste_source {
            if cp_source.inner() != source {
                return;
            }
            write_selection_to_pipe(fd, data);
        }
    }

    fn cancelled(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
    ) {
        // the DragSource destroys itself when dropped
        if self.finish_drag(source, true) {
            return;
        }
        self.copy_paste_source.take();
        source.destroy();
    }

    fn dnd_dropped(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
    ) {
        if let Some(window_id) = self.drag_source(source) {
            emit(window_id, DndEvent::SourceDropped);
        }
    }

    fn dnd_finished(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
    ) {
        self.finish_drag(source, false);
    }

    fn action(
        &mut self,
        _conn: &wayland_client::Connection,
        _qh: &wayland_client::QueueHandle<Self>,
        source: &WlDataSource,
        action: DndAction,
    ) {
        if let Some(window_id) = self.drag_source(source) {
            let op = from_action(action);
            if let Some(drag) = self.dnd.borrow_mut().source.as_mut() {
                drag.op = op;
            }
            emit(window_id, DndEvent::SourceAction(op));
        }
    }
}
