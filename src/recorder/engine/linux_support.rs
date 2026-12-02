use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinuxDisplayServer {
    Wayland,
    X11,
    Headless,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinuxCaptureBackend {
    PipeWirePortal,
    X11ShmGrab,
    KmsDrm,
    Unavailable,
}

impl LinuxDisplayServer {
    pub fn detect() -> Self {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            Self::Wayland
        } else if std::env::var_os("DISPLAY").is_some() {
            Self::X11
        } else {
            Self::Headless
        }
    }

    pub fn recommended_backend(self) -> LinuxCaptureBackend {
        match self {
            Self::Wayland => LinuxCaptureBackend::PipeWirePortal,
            Self::X11 => LinuxCaptureBackend::X11ShmGrab,
            Self::Headless => LinuxCaptureBackend::Unavailable,
        }
    }
}
