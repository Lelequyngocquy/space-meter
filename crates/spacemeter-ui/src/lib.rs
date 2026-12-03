pub mod app;
pub mod elevation;
pub mod format;
pub mod i18n;
pub mod ipc_client;
pub mod line_chart;
pub mod root_cause_view;
pub mod settings_view;
pub mod theme;
pub mod timeline;
pub mod tree_view;

pub use app::{ActiveView, LaunchOptions, Message, SpaceMeterApp, VisualizeMode};
pub use elevation::{apply_system_config_file, save_system_settings_selective, ApplyOutcome, UacElevationRunner, WindowsUacElevator};
pub use i18n::{strings, toggle_language, Strings};
pub use ipc_client::{ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot};
pub use line_chart::{build_plotted_series, group_hover_rows_alphabetical, HoverRowItem, LineAxisMode, PlottedSeries};
pub use root_cause_view::{
    build_explorer_args, build_root_cause_cards, folder_ignore_pattern, resolve_root_cause_detail, InspectedTarget,
    RootCauseCard, RootCauseDetail, SafeOsActions, WindowsSafeActions,
};
pub use settings_view::{validate_rules_toml, SettingsDraft};
pub use timeline::{normalize_selection, ts_to_x, x_to_ts, TimelinePreset};
pub use tree_view::{build_changed_depth_tree, ChangedTreeRow, TreeSortMode};
