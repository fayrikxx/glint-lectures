mod analysis;
mod bgra;
mod blocks;
mod components;
mod crop;
/// The files a recorded capture is made of: `frames.csv` and `events.csv` next to one PNG
/// per frame. Dev builds write them, `examples/replay.rs` reads them.
pub mod dump_format;
mod frame;
mod load;
mod rect;
pub mod replay;
mod slides;
mod slot;
#[cfg(test)]
mod synth;

pub use analysis::{Analysis, AnalysisState};
pub use bgra::{BgraFrame, RgbaImage};
pub use crop::CropArea;
pub use frame::Frame;
pub use load::Load;
pub use rect::Rect;
pub use slides::{SlideEvent, SlideKind};
pub use slot::{FrameSlot, SlotWait};
