pub mod idle;
pub mod pipe_server;
pub mod scheduler;
pub mod service;

pub use idle::{IdleDetector, WindowsIdleDetector};
pub use pipe_server::{PipeServer, ServiceRuntime};
pub use scheduler::{MultiVolumeScheduler, TickReport};
pub use service::{install_service, run_service_dispatcher, uninstall_service, SERVICE_DISPLAY_NAME, SERVICE_NAME};
