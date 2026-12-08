//! What an install of StreamLoop leaves in the user's Windows: the autostart value, the entry in Settings, Apps
//! and the Start menu link. Nothing here needs administrator rights.

pub mod autostart;
mod reg;
pub mod registration;
pub mod testing;
