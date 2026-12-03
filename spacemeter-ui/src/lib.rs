pub mod app;
pub mod elevation;
pub mod format;
pub mod i18n;
pub mod ipc_client;
pub mod loading;
pub mod root_cause_view;
pub mod settings_view;
pub mod theme;
pub mod timeline;
pub mod tree_view;
pub mod treemap;

pub use app::{ActiveView, DriveChoice, LaunchOptions, Message, SpaceMeterApp};
pub use elevation::{apply_system_config_file, save_system_settings_selective, ApplyOutcome, UacElevationRunner, WindowsUacElevator};
pub use i18n::{strings, toggle_language, Strings};
pub use ipc_client::{ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot};
pub use root_cause_view::{
    build_explorer_args, build_root_cause_cards, folder_ignore_pattern, resolve_root_cause_detail, InspectedTarget,
    RootCauseCard, RootCauseDetail, SafeOsActions, WindowsSafeActions,
};
pub use settings_view::{validate_rules_toml, SettingsDraft};
pub use timeline::{
    extract_peak_callouts, normalize_selection, sample_smooth_curve, split_polarity_runs, ts_to_x, x_to_ts,
    PeakCallout, TimelinePreset,
};
pub use tree_view::{build_changed_depth_tree, ChangedTreeRow, TreeBuildConfig, TreeSortMode};
pub use treemap::{build_treemap_items, compute_treemap_layout, TreemapItem, TreemapRect};
