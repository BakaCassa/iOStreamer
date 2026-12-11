pub mod mf_decoder;

use crate::protocol::Rotation;

#[derive(Debug, Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
    pub pts_us: u64,
    pub rotation: Rotation,
}
