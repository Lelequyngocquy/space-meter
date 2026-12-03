pub mod app;
pub mod charts;
pub mod format;
pub mod i18n;
pub mod inspector_view;
pub mod ipc_client;
pub mod root_cause_view;
pub mod theme;
pub mod timeline;

pub use app::{ActiveView, LaunchOptions, Message, SpaceMeterApp};
pub use charts::{compute_sunburst_arcs, compute_treemap_rects, hit_test_sunburst, ChartMode, ChartNode};
pub use i18n::{strings, toggle_language, Strings};
pub use inspector_view::{build_inspector_projection, InspectorProjection, InspectorState, SortOrder, TreeRow};
pub use ipc_client::{ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot};
pub use root_cause_view::{build_explorer_args, build_root_cause_cards, folder_ignore_pattern, RootCauseCard, SafeOsActions, WindowsSafeActions};
pub use timeline::{normalize_selection, ts_to_x, x_to_ts, TimelinePreset};
