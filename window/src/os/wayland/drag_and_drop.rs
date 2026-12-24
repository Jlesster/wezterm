use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;

use smithay_client_toolkit::data_device_manager::data_offer::DragOffer;
use smithay_client_toolkit::data_device_manager::data_source::DragSource;
use smithay_client_toolkit::data_device_manager::{ReadPipe, WritePipe};
use smithay_client_toolkit::shm::slot::Buffer;
use wayland_client::protocol::wl_data_device_manager::DndAction;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_shm;
use wayland_client::protocol::wl_surface::WlSurface;

use crate::{DndCommand, DndEvent, COPY, MOVE};

use super::state::WaylandState;
use super::WaylandConnection;

const MAX_DROP: u64 = 64 * 1024 * 1024;

#[derive(Default)]
pub(super) struct DndState {
    /// Drag currently over one of our windows
    pub hover: Option<(usize, DragOffer)>,
    /// Drop waiting to be finished
    pub dropped: Option<(usize, DragOffer)>,
    /// Drag that we started
    pub source: Option<Source>,
    /// Serial of the left button press, while it is held
    pub press_serial: Option<u32>,
}

const ICON_SIZE: i32 = 48;

struct DragIcon {
    surface: WlSurface,
    buffer: Buffer,
}

impl Drop for DragIcon {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

pub(super) struct Source {
    pub window_id: usize,
    pub source: DragSource,
    data: HashMap<String, Vec<u8>>,
    /// receivers waiting for the application to produce data
    pending: HashMap<String, Vec<WritePipe>>,
    pub op: u8,
    _icon: Option<DragIcon>,
}

impl Source {
    pub fn is(&self, other: &WlDataSource) -> bool {
        self.source.inner() == other
    }

    pub fn send(&mut self, mime: String, fd: WritePipe) {
        if let Some(data) = self.data.get(&mime) {
            write_in_thread(fd, data.clone());
            return;
        }
        let waiting = self.pending.entry(mime.clone()).or_default();
        waiting.push(fd);
        if waiting.len() == 1 {
            emit(self.window_id, DndEvent::SourceRequest(mime));
        }
    }
}

pub(super) fn to_action(ops: u8) -> DndAction {
    let mut action = DndAction::None;
    if ops & COPY != 0 {
        action |= DndAction::Copy;
    }
    if ops & MOVE != 0 {
        action |= DndAction::Move;
    }
    action
}

pub(super) fn from_action(action: DndAction) -> u8 {
    let mut ops = 0;
    if action.contains(DndAction::Copy) {
        ops |= COPY;
    }
    if action.contains(DndAction::Move) {
        ops |= MOVE;
    }
    ops
}

pub(super) fn emit(window_id: usize, event: DndEvent) {
    WaylandConnection::with_window_inner(window_id, move |inner| {
        inner.dispatch_dnd(event);
        Ok(())
    });
}

fn write_in_thread(mut fd: WritePipe, data: Vec<u8>) {
    // A blocking write on a private thread. Rust ignores SIGPIPE,
    // so a receiver that goes away just yields an error.
    std::thread::spawn(move || {
        if let Err(err) = fd.write_all(&data) {
            log::error!("while sending drag data: {err:#}");
        }
    });
}

fn read_all(mut pipe: ReadPipe) -> anyhow::Result<Vec<u8>> {
    let mut pfd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut result = vec![];
    let mut buf = [0u8; 65536];
    loop {
        anyhow::ensure!(
            unsafe { libc::poll(&mut pfd, 1, 3000) } == 1,
            "timed out reading drop data"
        );
        let size = pipe.read(&mut buf)?;
        if size == 0 {
            return Ok(result);
        }
        result.extend_from_slice(&buf[..size]);
        anyhow::ensure!(result.len() as u64 <= MAX_DROP, "dropped data is too large");
    }
}

/// Theme icon for the first file in the uri list, drawn clear of the pointer
fn render_icon(data: &[(String, Vec<u8>)]) -> Option<resvg::tiny_skia::Pixmap> {
    use resvg::{tiny_skia, usvg};

    let (_, list) = data.iter().find(|(mime, _)| mime == "text/uri-list")?;
    let path = String::from_utf8_lossy(list)
        .lines()
        .find(|line| !line.starts_with('#'))
        .and_then(|line| url::Url::parse(line.trim()).ok())?
        .to_file_path()
        .ok()?;

    let names = if path.is_dir() {
        vec!["inode-directory".to_string(), "folder".to_string()]
    } else {
        let mime = mime_guess::from_path(&path).first_or_octet_stream();
        vec![
            mime.essence_str().replace('/', "-"),
            format!("{}-x-generic", mime.type_()),
            "text-x-generic".to_string(),
        ]
    };
    let theme = freedesktop_icons::default_theme_gtk().unwrap_or_else(|| "Adwaita".into());
    let icon = names.iter().find_map(|name| {
        freedesktop_icons::lookup(name)
            .with_size(32)
            .with_theme(&theme)
            .find()
    })?;

    let bytes = std::fs::read(&icon).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(ICON_SIZE as u32, ICON_SIZE as u32)?;
    let place = |w: f32, h: f32| {
        let s = 32.0 / w.max(h);
        tiny_skia::Transform::from_row(s, 0.0, 0.0, s, 16.0, 14.0)
    };
    if icon.extension().is_some_and(|ext| ext == "png") {
        let png = tiny_skia::Pixmap::decode_png(&bytes).ok()?;
        pixmap.draw_pixmap(
            0,
            0,
            png.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            place(png.width() as f32, png.height() as f32),
            None,
        );
    } else {
        let tree = usvg::Tree::from_data(&bytes, &usvg::Options::default()).ok()?;
        let size = tree.size();
        resvg::render(
            &tree,
            place(size.width(), size.height()),
            &mut pixmap.as_mut(),
        );
    }
    Some(pixmap)
}

impl WaylandState {
    pub(super) fn dnd_command(&self, window_id: usize, command: DndCommand) {
        let mut dnd = self.dnd.borrow_mut();
        match command {
            DndCommand::Accept { op, mime } => {
                if let Some((id, offer)) = &dnd.hover {
                    if *id == window_id {
                        let mime = mime.filter(|_| op != 0);
                        let action = to_action(if mime.is_some() { op } else { 0 });
                        offer.accept_mime_type(offer.serial, mime);
                        offer.set_actions(action, action);
                    }
                }
            }
            DndCommand::Read { mime } => {
                let pipe = match &dnd.dropped {
                    Some((id, offer)) if *id == window_id => offer.receive(mime.clone()).ok(),
                    _ => None,
                };
                match pipe {
                    Some(pipe) => {
                        std::thread::spawn(move || {
                            let data = read_all(pipe).map_err(|err| log::error!("{err:#}")).ok();
                            emit(window_id, DndEvent::Data { mime, data });
                        });
                    }
                    None => emit(window_id, DndEvent::Data { mime, data: None }),
                }
            }
            DndCommand::Finish { op } => {
                if dnd.dropped.as_ref().map(|d| d.0) == Some(window_id) {
                    if let Some((_, offer)) = dnd.dropped.take() {
                        if op != 0 {
                            offer.finish();
                        }
                        offer.destroy();
                    }
                }
            }
            DndCommand::StartDrag { mimes, ops, data } => {
                drop(dnd);
                let started = self.start_drag(window_id, mimes, ops, data);
                emit(window_id, DndEvent::DragStarted(started));
            }
            DndCommand::Provide { mime, data } => {
                if let Some(source) = dnd.source.as_mut() {
                    let waiting = source.pending.remove(&mime).unwrap_or_default();
                    // dropping the pipes signals failure to the receiver
                    if let Some(data) = data {
                        for fd in waiting {
                            write_in_thread(fd, data.clone());
                        }
                        source.data.insert(mime, data);
                    }
                }
            }
            DndCommand::CancelDrag => {
                // destroying the source cancels the drag
                dnd.source.take();
            }
        }
    }

    fn make_icon(
        &self,
        qh: &wayland_client::QueueHandle<Self>,
        data: &[(String, Vec<u8>)],
    ) -> Option<DragIcon> {
        let pixmap = render_icon(data)?;
        let mut pool = self.mem_pool.borrow_mut();
        let (buffer, canvas) = pool
            .create_buffer(
                ICON_SIZE,
                ICON_SIZE,
                ICON_SIZE * 4,
                wl_shm::Format::Argb8888,
            )
            .ok()?;
        // premultiplied RGBA to little-endian ARGB
        for (out, px) in canvas
            .chunks_exact_mut(4)
            .zip(pixmap.data().chunks_exact(4))
        {
            out.copy_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        let surface = self.compositor.create_surface(qh);
        Some(DragIcon { surface, buffer })
    }

    fn start_drag(
        &self,
        window_id: usize,
        mimes: Vec<String>,
        ops: u8,
        data: Vec<(String, Vec<u8>)>,
    ) -> bool {
        let Some(serial) = self.dnd.borrow().press_serial else {
            return false;
        };
        let Some(surface) = self
            .window_by_id(window_id)
            .and_then(|w| w.borrow().dnd_surface())
        else {
            return false;
        };
        let Some(device) = self.data_device.as_ref() else {
            return false;
        };
        let qh = <crate::Connection as crate::ConnectionOps>::get()
            .unwrap()
            .wayland()
            .event_queue
            .borrow()
            .handle();
        let source =
            self.data_device_manager_state
                .create_drag_and_drop_source(&qh, mimes, to_action(ops));
        let icon = self.make_icon(&qh, &data);
        source.start_drag(device, &surface, icon.as_ref().map(|i| &i.surface), serial);
        if let Some(icon) = &icon {
            icon.buffer.attach_to(&icon.surface).ok();
            icon.surface.damage(0, 0, ICON_SIZE, ICON_SIZE);
            icon.surface.commit();
        }

        let mut dnd = self.dnd.borrow_mut();
        dnd.press_serial = None;
        dnd.source = Some(Source {
            window_id,
            source,
            data: data.into_iter().collect(),
            pending: HashMap::new(),
            op: 0,
            _icon: icon,
        });
        true
    }
}
