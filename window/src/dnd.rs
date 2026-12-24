//! Application driven drag and drop. Only implemented on Wayland.
use crate::Point;

pub const COPY: u8 = 1;
pub const MOVE: u8 = 2;

#[derive(Debug, Clone)]
pub enum DndCommand {
    /// Answer the drag that is currently over the window
    Accept {
        op: u8,
        mime: Option<String>,
    },
    /// Read one mime type of the dropped data
    Read {
        mime: String,
    },
    /// Complete the drop; 0 means cancelled
    Finish {
        op: u8,
    },
    /// Start dragging; must happen while the left button is held
    StartDrag {
        mimes: Vec<String>,
        ops: u8,
        data: Vec<(String, Vec<u8>)>,
    },
    /// Supply data that was asked for by SourceRequest
    Provide {
        mime: String,
        data: Option<Vec<u8>>,
    },
    CancelDrag,
}

#[derive(Debug, Clone)]
pub enum DndEvent {
    /// A drag entered or moved. coords are window pixels
    Motion {
        coords: Point,
        mimes: Vec<String>,
        ops: u8,
    },
    Leave,
    Drop {
        coords: Point,
        mimes: Vec<String>,
        ops: u8,
    },
    Data {
        mime: String,
        data: Option<Vec<u8>>,
    },
    DragStarted(bool),
    SourceTarget(Option<String>),
    SourceAction(u8),
    SourceDropped,
    SourceRequest(String),
    SourceFinished {
        cancelled: bool,
        op: u8,
    },
}
