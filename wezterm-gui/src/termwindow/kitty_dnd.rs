//! kitty drag and drop protocol: connects panes to the window system.
//!
//! Everything a pane sends is untrusted. It can only start a drag while the
//! user holds the left button in it, and can only read what the user drops
//! on it. No file is ever opened on a pane's behalf.
use crate::TermWindow;
use ::window::{DndCommand, DndEvent, MouseEvent, MouseEventKind, MousePress, Point, WindowOps};
use mux::pane::{Pane, PaneId};
use mux::Mux;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use wezterm_term::kitty_dnd::{encode, encode_data, Command, Request};

const URI_LIST: &str = "text/uri-list";
/// pixels the pointer must travel before a press becomes a drag
const THRESHOLD: isize = 8;
const MAX_QUEUED_READS: usize = 64;
/// Replies are written from the GUI thread, so keep them bounded
const MAX_REPLY: usize = 4 * 1024 * 1024;
const MAX_PRE_SENT: usize = 64 * 1024 * 1024;

/// (accepts, offers) per pane, recorded even before a window subscribes
static REGISTRY: std::sync::Mutex<std::collections::BTreeMap<PaneId, (Option<u32>, Option<u32>)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

pub fn record_dnd_state(pane_id: PaneId, command: &Command) {
    let mut registry = REGISTRY.lock().unwrap();
    let entry = registry.entry(pane_id).or_default();
    match command.request {
        Request::Accept => entry.0 = Some(command.id),
        Request::StopAccept => entry.0 = None,
        Request::EnableDrag => entry.1 = Some(command.id),
        Request::DisableDrag => entry.1 = None,
        Request::Reset => *entry = (None, None),
        _ => {}
    }
}

#[derive(Default)]
struct PaneState {
    /// Some(id) while the pane accepts drops
    accepts: Option<u32>,
    /// Some(id) while the pane offers drags
    offers: Option<u32>,
    /// its latest answer to the drag over it
    op: u8,
    wanted: Vec<String>,
}

struct Offer {
    ops: u8,
    mimes: Vec<String>,
    data: HashMap<usize, Vec<u8>>,
}

#[derive(Clone, Copy, PartialEq)]
struct Position {
    pane_id: PaneId,
    col: usize,
    row: usize,
    x: isize,
    y: isize,
}

enum Read {
    ForPane {
        index: u32,
        mime: String,
    },
    /// A pane that doesn't speak the protocol gets the paths pasted
    Paste(PaneId),
}

#[derive(Default)]
pub struct DndState {
    panes: HashMap<PaneId, PaneState>,
    // incoming
    hover: Option<Position>,
    hover_mimes: Vec<String>,
    dropped: Option<(PaneId, Vec<String>)>,
    reads: VecDeque<Read>,
    // outgoing
    press: Option<(PaneId, Point)>,
    gesture: bool,
    offer: Option<Offer>,
    /// the pane whose drag is running, and its mime types
    drag: Option<(PaneId, Vec<String>)>,
    starting: bool,
}

fn send(pane_id: PaneId, data: &str) {
    if let Some(pane) = Mux::get().get_pane(pane_id) {
        let mut writer = pane.writer();
        if let Err(err) = writer
            .write_all(data.as_bytes())
            .and_then(|_| writer.flush())
        {
            log::error!("kitty dnd: writing to pane {pane_id}: {err:#}");
        }
    }
}

impl TermWindow {
    fn dnd_sync(&mut self, pane_id: PaneId) {
        if let Some(&(accepts, offers)) = REGISTRY.lock().unwrap().get(&pane_id) {
            let state = self.dnd.panes.entry(pane_id).or_default();
            state.accepts = accepts;
            state.offers = offers;
        }
    }

    fn dnd_window(&self, command: DndCommand) {
        if let Some(window) = self.window.as_ref() {
            window.dnd(command);
        }
    }

    /// Find the pane and the cell within it under a window pixel position
    fn dnd_hit(&self, coords: Point) -> Option<(Position, Arc<dyn Pane>)> {
        let border = self.get_os_border();
        let tab_bar = if self.show_tab_bar && !self.config.tab_bar_at_bottom {
            self.tab_bar_pixel_height().unwrap_or(0.) as isize
        } else {
            0
        };
        let (padding_left, padding_top) = self.padding_left_top();
        let x = coords.x - padding_left as isize - border.left.get() as isize;
        let y = coords.y - padding_top as isize - tab_bar - border.top.get() as isize;
        let cw = self.render_metrics.cell_size.width;
        let ch = self.render_metrics.cell_size.height;
        if x < 0 || y < 0 || cw <= 0 || ch <= 0 {
            return None;
        }
        let col = (x / cw) as usize;
        let row = (y / ch) as usize;
        self.get_panes_to_render()
            .into_iter()
            .find(|p| {
                col >= p.left && col < p.left + p.width && row >= p.top && row < p.top + p.height
            })
            .map(|p| {
                (
                    Position {
                        pane_id: p.pane.pane_id(),
                        col: col - p.left,
                        row: row - p.top,
                        x: x - p.left as isize * cw,
                        y: y - p.top as isize * ch,
                    },
                    p.pane,
                )
            })
    }

    /// Observe mouse events to spot the start of a drag gesture
    pub(super) fn dnd_mouse(&mut self, event: &MouseEvent) {
        match event.kind {
            MouseEventKind::Press(MousePress::Left) => {
                self.dnd.gesture = false;
                self.dnd.offer = None;
                self.dnd.press = self
                    .dnd_hit(event.coords)
                    .map(|(pos, _)| (pos.pane_id, event.coords));
            }
            MouseEventKind::Release(MousePress::Left) => {
                self.dnd.press = None;
                self.dnd.gesture = false;
                if !self.dnd.starting {
                    self.dnd.offer = None;
                }
            }
            MouseEventKind::Move => {
                let Some((pane_id, start)) = self.dnd.press else {
                    return;
                };
                if self.dnd.gesture
                    || self.dnd.drag.is_some()
                    || (event.coords.x - start.x)
                        .abs()
                        .max((event.coords.y - start.y).abs())
                        < THRESHOLD
                {
                    return;
                }
                self.dnd_sync(pane_id);
                let Some(id) = self.dnd.panes.get(&pane_id).and_then(|p| p.offers) else {
                    return;
                };
                // report where the drag began, not where it is now
                let Some((pos, _)) = self.dnd_hit(start) else {
                    return;
                };
                self.dnd.gesture = true;
                send(
                    pane_id,
                    &encode(
                        id,
                        &format!("t=o:x={}:y={}:X={}:Y={}", pos.col, pos.row, pos.x, pos.y),
                        "",
                    ),
                );
            }
            _ => {}
        }
    }

    /// A request from the program running in a pane
    pub(super) fn dnd_request(&mut self, pane_id: PaneId, command: Command) {
        if Mux::get().get_pane(pane_id).is_none() {
            return;
        }
        let id = command.id;
        let state = self.dnd.panes.entry(pane_id).or_default();
        let drag_error = |name: &str| send(pane_id, &encode(id, "t=E", name));
        let dragging = matches!(&self.dnd.drag, Some((p, _)) if *p == pane_id);
        let gesture = self.dnd.gesture && matches!(self.dnd.press, Some((p, _)) if p == pane_id);

        match command.request {
            Request::Query => {}
            Request::Accept => state.accepts = Some(id),
            Request::StopAccept => {
                state.accepts = None;
                state.op = 0;
            }
            Request::Status { op, mimes } => {
                if state.accepts.is_none() {
                    return;
                }
                state.op = op.min(::window::MOVE);
                if !mimes.is_empty() {
                    state.wanted = mimes;
                }
                if self.dnd.hover.map(|h| h.pane_id) == Some(pane_id) {
                    let offered = &self.dnd.hover_mimes;
                    let mime = state.wanted.iter().find(|m| offered.contains(m)).cloned();
                    let op = state.op;
                    self.dnd_window(DndCommand::Accept { op, mime });
                }
            }
            Request::Read { index } => {
                let error = |name: &str| {
                    send(pane_id, &encode(id, &format!("t=R:x={index}"), name));
                };
                let Some((target, mimes)) = &self.dnd.dropped else {
                    return error("EPERM");
                };
                if *target != pane_id {
                    return error("EPERM");
                }
                if self.dnd.reads.len() >= MAX_QUEUED_READS {
                    return error("EMFILE");
                }
                let Some(mime) = mimes.get((index as usize).wrapping_sub(1)).cloned() else {
                    return error("ENOENT");
                };
                self.dnd.reads.push_back(Read::ForPane {
                    index,
                    mime: mime.clone(),
                });
                self.dnd_window(DndCommand::Read { mime });
            }
            Request::ReadRemote { index } => {
                send(
                    pane_id,
                    &encode(id, &format!("t=R:x={index}"), "EINVAL:not supported"),
                );
            }
            Request::Finish { op } => {
                if matches!(&self.dnd.dropped, Some((p, _)) if *p == pane_id) {
                    self.dnd.dropped = None;
                    self.dnd.reads.clear();
                    self.dnd_window(DndCommand::Finish {
                        op: op.min(::window::MOVE),
                    });
                }
            }
            Request::EnableDrag => state.offers = Some(id),
            Request::DisableDrag => state.offers = None,
            Request::Offer { ops, mimes } => {
                if state.offers.is_none() || !gesture || mimes.is_empty() {
                    return drag_error("EPERM");
                }
                self.dnd.offer = Some(Offer {
                    ops,
                    mimes,
                    data: HashMap::new(),
                });
            }
            Request::Present { index, data } => {
                if gesture {
                    if let Some(offer) = self.dnd.offer.as_mut() {
                        let total: usize = offer.data.values().map(Vec::len).sum();
                        if total + data.len() > MAX_PRE_SENT {
                            self.dnd.offer = None;
                            drag_error("EFBIG");
                        } else if index < offer.mimes.len() {
                            offer.data.insert(index, data);
                        }
                    }
                }
            }
            Request::Start => {
                if !gesture {
                    self.dnd.offer = None;
                    return drag_error("EPERM");
                }
                let Some(offer) = self.dnd.offer.take() else {
                    return drag_error("EPERM");
                };
                let mut pre_sent = offer.data;
                let data = offer
                    .mimes
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| pre_sent.remove(&i).map(|d| (m.clone(), d)))
                    .collect();
                self.dnd.drag = Some((pane_id, offer.mimes.clone()));
                self.dnd.starting = true;
                self.dnd_window(DndCommand::StartDrag {
                    mimes: offer.mimes,
                    ops: offer.ops,
                    data,
                });
            }
            Request::SourceData { index, data } => {
                if let Some((p, mimes)) = &self.dnd.drag {
                    if let (true, Some(mime)) = (*p == pane_id, mimes.get(index)) {
                        let mime = mime.clone();
                        self.dnd_window(DndCommand::Provide {
                            mime,
                            data: Some(data),
                        });
                    }
                }
            }
            Request::SourceError { index } => {
                if let Some((p, mimes)) = &self.dnd.drag {
                    if let (true, Some(mime)) = (*p == pane_id, mimes.get(index)) {
                        let mime = mime.clone();
                        self.dnd_window(DndCommand::Provide { mime, data: None });
                    }
                }
            }
            Request::Cancel => {
                if dragging {
                    self.dnd.drag = None;
                    self.dnd_window(DndCommand::CancelDrag);
                } else if gesture {
                    self.dnd.offer = None;
                }
            }
            Request::TooBig => {
                drag_error("EFBIG");
                if dragging {
                    self.dnd.drag = None;
                    self.dnd_window(DndCommand::CancelDrag);
                }
                self.dnd.offer = None;
            }
            Request::Reset => {
                self.dnd.panes.remove(&pane_id);
            }
        }
    }

    pub(super) fn dnd_event(&mut self, event: DndEvent) {
        match event {
            DndEvent::Motion { coords, mimes, ops } => self.dnd_motion(coords, mimes, ops),
            DndEvent::Leave => self.dnd_leave(),
            DndEvent::Drop { coords, mimes, ops } => self.dnd_drop(coords, mimes, ops),
            DndEvent::Data { mime, data } => self.dnd_data(mime, data),
            event => self.dnd_source_event(event),
        }
    }

    fn dnd_motion(&mut self, coords: Point, mimes: Vec<String>, ops: u8) {
        let position = self.dnd_hit(coords).map(|(pos, _)| pos);
        let previous = self.dnd.hover.map(|h| h.pane_id);
        let current = position.map(|p| p.pane_id);
        let moved = self.dnd.hover.map(|h| (h.pane_id, h.col, h.row))
            != position.map(|p| (p.pane_id, p.col, p.row));
        let entered = previous != current || self.dnd.hover_mimes != mimes;

        if previous != current {
            self.dnd_leave();
        }
        self.dnd.hover = position;
        self.dnd.hover_mimes = mimes.clone();

        if let Some(pane_id) = current {
            self.dnd_sync(pane_id);
        }
        let accepts = current
            .and_then(|p| self.dnd.panes.get_mut(&p))
            .and_then(|state| {
                if entered {
                    state.op = 0;
                    state.wanted.clear();
                }
                state.accepts
            });

        match (position, accepts) {
            (Some(pos), Some(id)) => {
                if entered {
                    // nothing is accepted until the program answers
                    self.dnd_window(DndCommand::Accept { op: 0, mime: None });
                }
                if moved || entered {
                    // the list is repeated on every move, as kitty does
                    send(
                        pos.pane_id,
                        &encode(
                            id,
                            &format!(
                                "t=m:x={}:y={}:X={}:Y={}:o={ops}",
                                pos.col, pos.row, pos.x, pos.y
                            ),
                            &mimes.join(" "),
                        ),
                    );
                }
            }
            _ => {
                if entered {
                    let mime = mimes.iter().find(|m| *m == URI_LIST).cloned();
                    self.dnd_window(DndCommand::Accept {
                        op: ::window::COPY,
                        mime,
                    });
                }
            }
        }
    }

    fn dnd_leave(&mut self) {
        let Some(hover) = self.dnd.hover.take() else {
            return;
        };
        self.dnd.hover_mimes.clear();
        if let Some(id) = self.dnd.panes.get(&hover.pane_id).and_then(|p| p.accepts) {
            send(hover.pane_id, &encode(id, "t=m:x=-1:y=-1:X=-1:Y=-1", ""));
        }
    }

    fn dnd_drop(&mut self, coords: Point, mimes: Vec<String>, ops: u8) {
        let position = self.dnd_hit(coords).map(|(pos, _)| pos);
        self.dnd.hover = None;
        self.dnd.hover_mimes.clear();
        self.dnd.reads.clear();
        let Some(pos) = position else {
            // padding or tab bar: paste into the active pane, as before
            match self.get_active_pane_or_overlay() {
                Some(pane) if mimes.iter().any(|m| m == URI_LIST) => {
                    self.dnd.reads.push_back(Read::Paste(pane.pane_id()));
                    self.dnd_window(DndCommand::Read {
                        mime: URI_LIST.to_string(),
                    });
                }
                _ => self.dnd_window(DndCommand::Finish { op: 0 }),
            }
            return;
        };
        self.dnd_sync(pos.pane_id);
        match self.dnd.panes.get(&pos.pane_id) {
            Some(PaneState {
                accepts: Some(id),
                op,
                ..
            }) if *op != 0 => {
                send(
                    pos.pane_id,
                    &encode(
                        *id,
                        &format!(
                            "t=M:x={}:y={}:X={}:Y={}:o={ops}",
                            pos.col, pos.row, pos.x, pos.y
                        ),
                        &mimes.join(" "),
                    ),
                );
                self.dnd.dropped = Some((pos.pane_id, mimes));
            }
            Some(PaneState {
                accepts: Some(_), ..
            }) => self.dnd_window(DndCommand::Finish { op: 0 }),
            _ if mimes.iter().any(|m| m == URI_LIST) => {
                self.dnd.reads.push_back(Read::Paste(pos.pane_id));
                self.dnd_window(DndCommand::Read {
                    mime: URI_LIST.to_string(),
                });
            }
            _ => self.dnd_window(DndCommand::Finish { op: 0 }),
        }
    }

    fn dnd_data(&mut self, mime: String, data: Option<Vec<u8>>) {
        // replies can finish out of order, so match on the mime type
        let Some(at) = self.dnd.reads.iter().position(|r| match r {
            Read::ForPane { mime: m, .. } => *m == mime,
            Read::Paste(_) => mime == URI_LIST,
        }) else {
            return;
        };
        match self.dnd.reads.remove(at) {
            Some(Read::ForPane { index, .. }) => {
                let Some((pane_id, _)) = self.dnd.dropped else {
                    return;
                };
                let id = self
                    .dnd
                    .panes
                    .get(&pane_id)
                    .and_then(|p| p.accepts)
                    .unwrap_or(0);
                let reply = match data {
                    Some(data) if data.len() <= MAX_REPLY => {
                        encode_data(id, &format!("t=r:x={index}"), &data)
                    }
                    Some(_) => encode(id, &format!("t=R:x={index}"), "EFBIG"),
                    None => encode(id, &format!("t=R:x={index}"), "EIO"),
                };
                send(pane_id, &reply);
            }
            Some(Read::Paste(pane_id)) => {
                let text = data.map(|d| String::from_utf8_lossy(&d).into_owned());
                let pasted = text.is_some();
                if let (Some(text), Some(pane)) = (text, Mux::get().get_pane(pane_id)) {
                    let paths: String = text
                        .lines()
                        .filter(|line| !line.starts_with('#'))
                        .filter_map(|line| url::Url::parse(line.trim()).ok())
                        .filter_map(|url| url.to_file_path().ok())
                        .map(|path| {
                            self.config
                                .quote_dropped_files
                                .escape(&path.to_string_lossy())
                                + " "
                        })
                        .collect();
                    if let Err(err) = pane.send_paste(&paths) {
                        log::error!("kitty dnd: paste: {err:#}");
                    }
                }
                self.dnd_window(DndCommand::Finish {
                    op: if pasted { ::window::COPY } else { 0 },
                });
            }
            None => {}
        }
    }

    fn dnd_source_event(&mut self, event: DndEvent) {
        let Some((pane_id, mimes)) = self.dnd.drag.clone() else {
            return;
        };
        let id = self
            .dnd
            .panes
            .get(&pane_id)
            .and_then(|p| p.offers)
            .unwrap_or(0);
        let index = |mime: &str| mimes.iter().position(|m| m == mime);
        let reply = match event {
            DndEvent::DragStarted(ok) => {
                self.dnd.starting = false;
                if ok {
                    encode(id, "t=E", "OK")
                } else {
                    self.dnd.drag = None;
                    encode(id, "t=E", "EPERM")
                }
            }
            DndEvent::SourceTarget(Some(mime)) => match index(&mime) {
                Some(i) => encode(id, &format!("t=e:x=1:y={i}"), ""),
                None => return,
            },
            DndEvent::SourceTarget(None) => return,
            DndEvent::SourceAction(op) => encode(id, &format!("t=e:x=2:o={op}"), ""),
            DndEvent::SourceDropped => encode(id, "t=e:x=3", ""),
            DndEvent::SourceRequest(mime) => match index(&mime) {
                Some(i) => encode(id, &format!("t=e:x=5:y={i}"), ""),
                None => {
                    self.dnd_window(DndCommand::Provide { mime, data: None });
                    return;
                }
            },
            DndEvent::SourceFinished { cancelled, op } => {
                self.dnd.drag = None;
                if cancelled {
                    encode(id, "t=e:x=4:y=1", "")
                } else {
                    encode(id, &format!("t=e:x=4:y=0:o={op}"), "")
                }
            }
            _ => return,
        };
        send(pane_id, &reply);
    }
}
