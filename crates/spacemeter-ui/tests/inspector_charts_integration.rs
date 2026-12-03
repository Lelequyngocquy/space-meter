use iced::{Point, Rectangle, Size};
use spacemeter_core::{
    AggregatedFolderDelta, AppLanguage, EstimateStatus, FileEvent, FileEventKind, Frn, IntervalReport, QueryRange,
};
use spacemeter_ui::{
    build_inspector_projection, compute_sunburst_arcs, compute_treemap_rects, hit_test_sunburst, ChartMode,
    InspectorState, LaunchOptions, Message, SortOrder, SpaceMeterApp,
};
use std::time::{Duration, Instant};

#[test]
fn inspector_renders_2000_folders_fast_and_synchronizes_drilldown_tree_charts_and_top_files() {
    let mut folders = Vec::with_capacity(2000);
    for i in 0..2000u64 {
        let group = i % 20;
        let sub = (i / 20) % 10;
        let delta = if i % 5 == 0 { -((i as i64 + 1) * 100_000) } else { (i as i64 + 1) * 250_000 };
        folders.push(AggregatedFolderDelta {
            dir_frn: Frn(100 + i),
            path_hint: format!(r"D:\Projects\Group_{group:02}\Module_{sub:02}\Leaf_{i:04}"),
            delta_bytes: delta,
            moved_bytes: if i == 7 { 500_000_000 } else { 0 },
            estimate_status: if i % 50 == 0 { EstimateStatus::Estimated } else { EstimateStatus::Exact },
            root_cause_id: None,
        });
    }
    let files = vec![
        FileEvent { volume_id: 1, bucket_ts: 1500, frn: Frn(9001), parent_frn: Frn(101), file_name: "big_build.pdb".to_string(), delta_bytes: 120 * 1_048_576, event_kind: FileEventKind::Grow, estimate_status: EstimateStatus::Exact },
        FileEvent { volume_id: 1, bucket_ts: 1500, frn: Frn(9002), parent_frn: Frn(105), file_name: "old_archive.zip".to_string(), delta_bytes: -80 * 1_048_576, event_kind: FileEventKind::Delete, estimate_status: EstimateStatus::Exact },
    ];
    let report = IntervalReport {
        volume_id: 1,
        range: QueryRange { start_ts: 1000, end_ts: 4600 },
        top_folders: folders,
        top_files: files,
        tracked_delta_bytes: 2_000_000_000,
        hidden_delta_bytes: 0,
        resync_gaps: Vec::new(),
        has_estimated: true,
    };
    let mut state = InspectorState::default();
    let started = Instant::now();
    let proj = build_inspector_projection(&report, &state, AppLanguage::En);
    let bounds = Rectangle::new(Point::ORIGIN, Size::new(600.0, 340.0));
    let tiles = compute_treemap_rects(&proj.chart_nodes, bounds);
    let slices = compute_sunburst_arcs(&proj.chart_nodes, 150.0);
    assert!(started.elapsed() < Duration::from_millis(80), "2000-folder projection + layout took {:?}", started.elapsed());
    assert!(!tiles.is_empty());
    assert!(!slices.is_empty());
    assert_eq!(proj.visible_rows[0].path, "D:");
    state.toggle_expand("D:");
    let expanded_proj = build_inspector_projection(&report, &state, AppLanguage::En);
    assert!(expanded_proj.visible_rows.iter().any(|r| r.path == r"D:\Projects" && r.depth == 1));
    state.drill_into(Some(r"D:\Projects\Group_01".to_string()));
    let drilled = build_inspector_projection(&report, &state, AppLanguage::En);
    assert!(drilled.breadcrumbs.iter().any(|(label, _)| label == "Group_01"));
    assert!(drilled.visible_rows.iter().all(|r| r.path.starts_with(r"D:\Projects\Group_01\")));
    assert_eq!(drilled.top_files.len(), 1);
    assert_eq!(drilled.top_files[0].file_name, "big_build.pdb");
    let drilled_slices = compute_sunburst_arcs(&drilled.chart_nodes, 150.0);
    let s0 = &drilled_slices[0];
    let mid_r = (s0.inner_r + s0.outer_r) * 0.5;
    let mid_a = (s0.start_angle + s0.end_angle) * 0.5;
    let hit = hit_test_sunburst(Point::new(300.0 + mid_r * mid_a.cos(), 170.0 + mid_r * mid_a.sin()), Point::new(300.0, 170.0), &drilled_slices).unwrap();
    assert_eq!(hit.path, s0.path);
    state.sort_order = SortOrder::Freed;
    let freed_sorted = build_inspector_projection(&report, &state, AppLanguage::En);
    assert!(freed_sorted.visible_rows.first().unwrap().delta_bytes <= freed_sorted.visible_rows.last().unwrap().delta_bytes);
    state.search_query = "Module_02".to_string();
    let searched = build_inspector_projection(&report, &state, AppLanguage::En);
    assert!(!searched.visible_rows.is_empty());
    assert!(searched.visible_rows.iter().all(|r| r.path.contains("Module_02")));
    let (mut app, _) = SpaceMeterApp::boot(LaunchOptions::default());
    let _ = app.update(Message::InspectorChartMode(ChartMode::Sunburst));
    assert_eq!(app.inspector.chart_mode, ChartMode::Sunburst);
    let _ = app.update(Message::InspectorDrillDown(Some(r"D:\Projects\Group_01".to_string())));
    assert_eq!(app.inspector.drill_root.as_deref(), Some(r"D:\Projects\Group_01"));
    let _ = app.update(Message::InspectorDrillUp);
    assert_eq!(app.inspector.drill_root.as_deref(), Some(r"D:\Projects"));
}
