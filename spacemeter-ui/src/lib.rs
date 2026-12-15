pub mod app;
pub mod elevation;
pub mod export_log;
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
pub mod window_chrome;

pub use app::{ActiveView, DriveChoice, LaunchOptions, Message, SpaceMeterApp};
pub use elevation::{apply_system_config_file, save_system_settings_selective, ApplyOutcome, UacElevationRunner, WindowsUacElevator};
pub use export_log::{
    build_export_context_query, build_export_document, can_export_visible_log, collect_visible_export_scope,
    default_export_filename, render_and_write_export, DiagnosticExportDocument, ExportBuildInput, ExportEligibility,
    LogSaveTarget, WindowsLogSaveTarget,
};
pub use i18n::{strings, toggle_language, Strings};
pub use ipc_client::{ConnectionState, IpcError, NamedPipeClient, ServiceClient, ServiceSnapshot};
pub use root_cause_view::{
    build_explorer_args, file_event_badge, folder_ignore_pattern, resolve_root_cause_detail, InspectedTarget,
    RootCauseDetail, SafeOsActions, WindowsSafeActions,
};
pub use settings_view::{validate_rules_toml, SettingsDraft};
pub use timeline::{
    all_level_series_paths, build_breadcrumb_segments, build_chart_series, compute_positive_y_ceiling,
    hit_test_series_line, index_to_x, is_drillable_series, is_series_hidden, norm_to_y_value, selection_net_delta,
    x_to_nearest_index, y_value_to_norm, IndexSelection, TimelinePreset, YScaleMode, HERO_CANVAS_HEIGHT,
    LINE_CLICK_HIT_RADIUS_PX,
};
pub use tree_view::{
    build_level_rows, ChangedLevelRow, LevelBuildConfig, TreeSortMode, COMPACT_DELTA_PANEL_HEIGHT,
};
pub use treemap::{build_treemap_items, compute_treemap_layout, TreemapItem, TreemapRect};
pub use window_chrome::{apply_native_window_chrome, load_window_icon};
