//! What an install of StreamLoop leaves in the user's Windows: the autostart value, the entry in Settings, Apps
//! and the Start menu link; and the install itself, from the exe's own release. Nothing here needs administrator
//! rights.

pub mod autostart;
pub mod cli;
pub mod install;
pub mod quit;
mod reg;
pub mod registration;
pub mod source;
#[cfg(test)]
mod test_server;
pub mod testing;
pub mod uninstall;
