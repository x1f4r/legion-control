//! Speaking to a holder over its socket, from the node and the tools of the same machine.

use std::path::Path;

use legion_proto::ErrorBody;
use legion_wire::hold::{Attach, HoldHello, ReadReply, ReadReq, Share, WaitReply, WaitReq};
use legion_wire::{BoxRead, BoxWrite, FrameReader, FrameWriter};

use crate::not_yet;

/// A viewer's connection to a holder. Its first frame has been read.
pub struct HolderConn {
    /// What the holder sends.
    pub read: FrameReader<BoxRead>,
    /// What goes to it.
    pub write: FrameWriter<BoxWrite>,
    /// How it introduced itself.
    pub hello: HoldHello,
}

/// Attaches a viewer to the holder in this directory. What the viewer may do stands in `attach`; the
/// holder believes it.
pub async fn connect(dir: &Path, attach: &Attach) -> Result<HolderConn, ErrorBody> {
    let _ = (dir, attach);
    Err(not_yet())
}

/// Reads output without acknowledging it.
pub async fn read(dir: &Path, req: &ReadReq) -> Result<ReadReply, ErrorBody> {
    let _ = (dir, req);
    Err(not_yet())
}

/// Waits until something was written, or the program ended.
pub async fn wait(dir: &Path, req: &WaitReq) -> Result<WaitReply, ErrorBody> {
    let _ = (dir, req);
    Err(not_yet())
}

/// Types something into the terminal, and says from which offset on its output can answer it.
pub async fn send(dir: &Path, bytes: &[u8]) -> Result<u64, ErrorBody> {
    let _ = (dir, bytes);
    Err(not_yet())
}

/// Changes the size of the terminal.
pub async fn resize(dir: &Path, cols: u16, rows: u16) -> Result<(), ErrorBody> {
    let _ = (dir, cols, rows);
    Err(not_yet())
}

/// Hangs up on the program, and ends it if it stays.
pub async fn close(dir: &Path) -> Result<(), ErrorBody> {
    let _ = dir;
    Err(not_yet())
}

/// Replaces the list of those who may look, and gives it as it is now: the holder has filled in
/// from where on each of them sees the output.
pub async fn share(dir: &Path, shared: &[Share]) -> Result<Vec<Share>, ErrorBody> {
    let _ = (dir, shared);
    Err(not_yet())
}
