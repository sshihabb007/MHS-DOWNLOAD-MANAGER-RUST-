use std::ffi::c_void;
use std::path::Path;
use std::sync::{Arc, Mutex};

use mhs_core::models::{DownloadStatus, SegmentChunk};
use mhs_storage::ThemeRegistry;
use mhs_ui::widgets::layout::any_hitboxes_overlap;
use mhs_ui::widgets::ribbon::{RibbonActionId, RibbonBar, RibbonHit};
use mhs_ui::widgets::segment_map::{
    PieceState, SegmentMapBar, SegmentVisualState, TORRENT_BITMAP_BUCKETS,
    classify_http_segment_state,
};
use mhs_ui::widgets::sidebar::{SidebarFilterId, SidebarHit, TransfersSidebar};
use mhs_ui::widgets::sparkline::{SPARKLINE_SAMPLE_CAPACITY, SpeedSparkline, SpeedUnit};
use mhs_ui::widgets::tabs::{TabItem, TabNavKey, TabStrip};
use mhs_ui::widgets::text_input::{
    Button, ButtonVariant, Checkbox, CheckedListBox, Dropdown, MemoryClipboard, ModalDialogFrame,
    Slider, TextInput, TextInputKey, draw_group_box, draw_section_banner,
};
use mhs_ui::widgets::uia::{
    UiaControlType, UiaNodeInfo, UiaNodeProvider, UiaToggleState, UiaTreeSnapshot,
};
use mhs_ui::widgets::virtual_grid::{
    DroppedTarget, GridColumnId, GridDropTarget, GridHitTarget, GridKeyModifiers, GridNavKey,
    VirtualGrid, build_cf_hdrop_payload, create_hdrop_data_object,
    extract_dropped_targets_from_paths, extract_dropped_targets_from_text, parse_cf_hdrop_bytes,
};
use mhs_ui::widgets::{DrawCommand, DrawList, RectF, render_draw_list};
use mhs_ui::{
    BrushCache, ChromeWindow, ChromeWindowConfig, ColorToken, D2dDeviceManager, DownloadRowView,
    FontCache, QueueSummaryView, ThemePaletteRuntime, UiSnapshot,
};
use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, E_FAIL, E_INVALIDARG, E_POINTER, POINTL, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, DVTARGETDEVICE, FORMATETC, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::System::Variant::{VT_ARRAY, VT_BOOL, VT_BSTR, VT_I4, VT_R8, VariantClear};
use windows::Win32::UI::Accessibility::{
    IRawElementProviderSimple, ToggleState_On, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_ControlTypePropertyId, UIA_IsEnabledPropertyId, UIA_NamePropertyId, UIA_PATTERN_ID,
    UIA_ToggleToggleStatePropertyId, UIA_ValueValuePropertyId,
};
use windows::core::{IUnknown, Interface};

fn make_row(idx: usize) -> DownloadRowView {
    let status = match idx % 6 {
        0 => DownloadStatus::Downloading,
        1 => DownloadStatus::Completed,
        2 => DownloadStatus::Paused,
        3 => DownloadStatus::Queued,
        4 => DownloadStatus::Error,
        _ => DownloadStatus::Connecting,
    };
    let total_bytes = ((idx % 500) + 1) as i64 * 1_048_576;
    let percent = if status == DownloadStatus::Completed {
        100.0
    } else {
        ((idx * 17) % 99) as f64 + 0.5
    };
    let downloaded_bytes = ((total_bytes as f64) * (percent / 100.0)) as i64;
    let speed_bps = if status == DownloadStatus::Downloading {
        ((idx % 40) + 1) as f64 * 524_288.0
    } else {
        0.0
    };
    let eta_seconds = if speed_bps > 1.0 {
        ((total_bytes - downloaded_bytes) as f64 / speed_bps) as i64
    } else {
        -1
    };
    let cat = match idx % 5 {
        0 => "Video",
        1 => "Documents",
        2 => "Compressed",
        3 => "Music",
        _ => "Programs",
    };

    DownloadRowView {
        id: format!("dl-{idx:06}"),
        url: format!("https://cdn.example.invalid/files/archive-{idx:06}.zip"),
        file_name: format!("file_{:06}.zip", 100_000usize.saturating_sub(idx)),
        save_directory: "C:\\Users\\Test\\Downloads".to_string(),
        category_name: cat.to_string(),
        queue_name: if idx.is_multiple_of(3) {
            "Night Queue".to_string()
        } else {
            "Main Download Queue".to_string()
        },
        status,
        status_text: format!("{status:?}"),
        total_bytes,
        downloaded_bytes,
        percent,
        speed_bps,
        eta_seconds,
        date_added: format!("2026-{:02}-{:02} 10:00:00", (idx % 12) + 1, (idx % 28) + 1),
        last_try_date: "2026-12-04 10:00:00".to_string(),
        checksum_status: String::new(),
        expected_checksum: String::new(),
        computed_checksum: String::new(),
        sha256_hex: String::new(),
        is_active: status == DownloadStatus::Downloading || status == DownloadStatus::Connecting,
        is_private: false,
        is_hls: false,
        is_torrent: idx.is_multiple_of(11),
        is_ytdlp: false,
        is_gallery: false,
        resume_supported: true,
        max_connections: 8,
        use_item_speed_limit: false,
        item_speed_limit_kb: 0,
        server_ip: "198.51.100.10".to_string(),
        server_country_code: "US".to_string(),
        torrent_uploaded_bytes: 0,
        torrent_upload_speed_bps: 0.0,
        torrent_active_peers: 0,
        torrent_listen_port: 0,
        active_workers: if status == DownloadStatus::Downloading {
            4
        } else {
            0
        },
        segments: Vec::new(),
        torrent_pieces: Vec::new(),
        referer: String::new(),
        description: String::new(),
        auth_user: String::new(),
        auth_password: String::new(),
        archive_password: String::new(),
        etag: String::new(),
        etag_host: String::new(),
        auto_extract: false,
        bypass_debrid: false,
        show_complete_dialog: true,
        open_when_complete: false,
        exit_app_on_complete: false,
        deferred_rename_target: String::new(),
        speed_limit_kbps: 0,
        torrent_files: Vec::new(),
        torrent_peers: Vec::new(),
        torrent_trackers: Vec::new(),
    }
}

#[test]
fn virtual_grid_100k_slicing_sort_selection_and_resize() {
    let rows: Vec<DownloadRowView> = (0..100_000).map(make_row).collect();
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let viewport = RectF::new(0.0, 0.0, 1280.0, 720.0);

    let mut grid = VirtualGrid::new();
    assert_eq!(grid.columns().len(), 8);
    let expected_titles = [
        "#",
        "FILE NAME",
        "SIZE",
        "PROGRESS",
        "SPEED",
        "ETA",
        "STATUS",
        "DATE ADDED",
    ];
    for (col, title) in grid.columns().iter().zip(expected_titles.iter()) {
        assert_eq!(col.title, *title);
    }

    grid.sync_rows(&rows);
    let mut draw_list = DrawList::new();

    // Frame 1 at top (scroll = 0)
    grid.build_draw_list(&rows, viewport, &palette, &mut draw_list);
    let visible_top = grid.last_rendered_range();
    assert!(
        visible_top.len() <= 24,
        "1280x720 grid must slice to ~20-23 rows (+2 overscan), got {}",
        visible_top.len()
    );
    assert_eq!(visible_top.start, 0);
    assert!(draw_list.contains_text(&rows[0].file_name));
    assert!(!draw_list.contains_text(&rows[50_000].file_name));

    // Scroll to middle (row 50,000) and verify steady-state DrawList zero heap churn after warm-up
    grid.set_scroll_offset_y(50_000.0 * grid.row_height(), rows.len(), viewport);
    draw_list.clear();
    grid.build_draw_list(&rows, viewport, &palette, &mut draw_list);
    let visible_mid = grid.last_rendered_range();
    assert_eq!(visible_mid.start, 50_000);
    assert!(visible_mid.len() <= 24);
    assert!(draw_list.contains_text(&rows[50_000].file_name));
    assert!(!draw_list.contains_text(&rows[0].file_name));

    // Warm-up another frame and ensure capacities stop growing when scrolling
    let cap_cmds = draw_list.commands_capacity();
    let cap_text = draw_list.text_capacity();
    let cap_pts = draw_list.points_capacity();
    grid.set_scroll_offset_y(60_000.0 * grid.row_height(), rows.len(), viewport);
    draw_list.clear();
    grid.build_draw_list(&rows, viewport, &palette, &mut draw_list);
    assert_eq!(draw_list.commands_capacity(), cap_cmds);
    assert_eq!(draw_list.text_capacity(), cap_text);
    assert_eq!(draw_list.points_capacity(), cap_pts);

    // Column sorting ascending & descending across all 8 columns
    for col_id in GridColumnId::ALL {
        grid.sort_by(&rows, col_id, true);
        assert_eq!(grid.sort_column(), Some(col_id));
        assert!(grid.sort_ascending());
        assert_eq!(grid.sort_order().len(), rows.len());

        let first_asc = grid.visual_to_data_index(0).expect("row 0");
        let last_asc = grid.visual_to_data_index(rows.len() - 1).expect("last row");

        grid.toggle_sort(&rows, col_id);
        assert!(!grid.sort_ascending());
        let first_desc = grid.visual_to_data_index(0).expect("row 0 desc");
        let last_desc = grid
            .visual_to_data_index(rows.len() - 1)
            .expect("last row desc");

        match col_id {
            GridColumnId::Index => {
                assert!(first_asc <= last_asc);
                assert!(first_desc >= last_desc);
            }
            GridColumnId::FileName => {
                assert!(
                    rows[first_asc].file_name.to_ascii_lowercase()
                        <= rows[last_asc].file_name.to_ascii_lowercase()
                );
                assert!(
                    rows[first_desc].file_name.to_ascii_lowercase()
                        >= rows[last_desc].file_name.to_ascii_lowercase()
                );
            }
            GridColumnId::Size => {
                assert!(rows[first_asc].total_bytes <= rows[last_asc].total_bytes);
                assert!(rows[first_desc].total_bytes >= rows[last_desc].total_bytes);
            }
            GridColumnId::Progress => {
                assert!(rows[first_asc].percent <= rows[last_asc].percent);
                assert!(rows[first_desc].percent >= rows[last_desc].percent);
            }
            GridColumnId::Speed => {
                assert!(rows[first_asc].speed_bps <= rows[last_asc].speed_bps);
                assert!(rows[first_desc].speed_bps >= rows[last_desc].speed_bps);
            }
            GridColumnId::TimeLeft => {
                assert!(rows[first_asc].eta_seconds <= rows[last_asc].eta_seconds);
                assert!(rows[first_desc].eta_seconds >= rows[last_desc].eta_seconds);
            }
            GridColumnId::Status => {
                assert!(rows[first_asc].status.code() <= rows[last_asc].status.code());
                assert!(rows[first_desc].status.code() >= rows[last_desc].status.code());
            }
            GridColumnId::Added => {
                assert!(rows[first_asc].date_added <= rows[last_asc].date_added);
                assert!(rows[first_desc].date_added >= rows[last_desc].date_added);
            }
        }
    }

    // Multi-select: Click, Ctrl+Click, Shift+Click, Ctrl+A, Keyboard Nav
    grid.sort_by(&rows, GridColumnId::FileName, true);
    grid.click_row(
        10,
        GridKeyModifiers {
            ctrl: false,
            shift: false,
        },
        rows.len(),
    );
    assert_eq!(grid.selected_count(), 1);
    assert_eq!(grid.focused_visual_row(), Some(10));

    grid.click_row(
        15,
        GridKeyModifiers {
            ctrl: true,
            shift: false,
        },
        rows.len(),
    );
    assert_eq!(grid.selected_count(), 2);

    grid.click_row(
        12,
        GridKeyModifiers {
            ctrl: false,
            shift: true,
        },
        rows.len(),
    );
    // Shift from anchor=15 to 12 selects rows 12..=15 -> 4 rows
    assert_eq!(grid.selected_count(), 4);

    grid.select_all(rows.len());
    assert_eq!(grid.selected_count(), rows.len());

    // Keyboard navigation clears range and follows focus
    assert!(grid.handle_key(
        GridNavKey::Home,
        GridKeyModifiers {
            ctrl: false,
            shift: false
        },
        rows.len(),
        viewport
    ));
    assert_eq!(grid.focused_visual_row(), Some(0));
    assert_eq!(grid.selected_count(), 1);
    assert!(grid.handle_key(
        GridNavKey::Down,
        GridKeyModifiers {
            ctrl: false,
            shift: true
        },
        rows.len(),
        viewport
    ));
    assert_eq!(grid.focused_visual_row(), Some(1));
    assert_eq!(grid.selected_count(), 2);

    // Column width resize clamping
    let col0_min = grid.columns()[0].min_width;
    let col0_max = grid.columns()[0].max_width;
    assert_eq!(grid.set_column_width(0, 5.0), col0_min);
    assert_eq!(grid.set_column_width(0, 10_000.0), col0_max);

    // Hit testing header vs divider vs body row
    assert!(matches!(
        grid.hit_test(16.0, 10.0, viewport, rows.len()),
        Some(GridHitTarget::Header(GridColumnId::Index))
    ));
    assert!(matches!(
        grid.hit_test(col0_max, 10.0, viewport, rows.len()),
        Some(GridHitTarget::ColumnDivider(GridColumnId::Index))
    ));
    assert!(matches!(
        grid.hit_test(col0_max + 40.0, 10.0, viewport, rows.len()),
        Some(GridHitTarget::Header(GridColumnId::FileName))
    ));
    assert!(matches!(
        grid.hit_test(
            col0_max + 40.0,
            grid.header_height() + 10.0,
            viewport,
            rows.len()
        ),
        Some(GridHitTarget::Row(_))
    ));

    // CF_HDROP payload round-trip + dropped target validation
    let p1 = Path::new("C:\\Downloads\\installer.exe");
    let p2 = Path::new("D:\\Media\\sample.mp4");
    let hdrop_bytes = build_cf_hdrop_payload(&[p1, p2]).expect("build CF_HDROP payload");
    let parsed_paths = parse_cf_hdrop_bytes(&hdrop_bytes).expect("parse CF_HDROP payload");
    assert_eq!(
        parsed_paths,
        vec![
            "C:\\Downloads\\installer.exe".to_string(),
            "D:\\Media\\sample.mp4".to_string()
        ]
    );

    let extracted = extract_dropped_targets_from_text(
        "https://example.com/archive.zip\njavascript:alert(1)\nmagnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\nC:\\Temp\\foo.torrent\n",
    );
    assert_eq!(
        extracted,
        vec![
            DroppedTarget::Url("https://example.com/archive.zip".to_string()),
            DroppedTarget::Url(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string()
            ),
            DroppedTarget::FilePath("C:\\Temp\\foo.torrent".into()),
        ]
    );
    let safe_paths = extract_dropped_targets_from_paths(&[
        "C:\\Users\\Test\\sample.torrent".to_string(),
        "\\\\evil\\share\\payload.exe".to_string(),
        "C:\\bad\npath.txt".to_string(),
    ]);
    assert_eq!(
        safe_paths,
        vec![DroppedTarget::FilePath(
            "C:\\Users\\Test\\sample.torrent".into()
        )]
    );
    let _drop_target: windows::Win32::System::Ole::IDropTarget =
        GridDropTarget::new(std::sync::Arc::new(|_| {})).into();
}

#[test]
fn segment_map_128_http_and_512_torrent_bounds_and_non_overlap() {
    let bounds = RectF::new(16.0, 20.0, 640.0, 24.0);
    let bar = SegmentMapBar::new();
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);

    // 1..=128 HTTP segments
    for seg_count in [1usize, 8, 128] {
        let total = 128 * 1024 * 1024_i64;
        let step = total / seg_count as i64;
        let segments: Vec<SegmentChunk> = (0..seg_count)
            .map(|i| {
                let start = i as i64 * step;
                let end = if i + 1 == seg_count {
                    total - 1
                } else {
                    (i as i64 + 1) * step - 1
                };
                let span = end - start + 1;
                let downloaded = match i % 3 {
                    0 => span,
                    1 => span / 2,
                    _ => 0,
                };
                SegmentChunk {
                    segment_index: (i + 1) as i32,
                    start_byte: start,
                    end_byte: end,
                    downloaded_bytes: downloaded,
                    segment_state: if downloaded == span {
                        "Completed.".to_string()
                    } else if downloaded > 0 {
                        "Receiving data...".to_string()
                    } else {
                        "Paused".to_string()
                    },
                    ..Default::default()
                }
            })
            .collect();

        let rects = bar.compute_http_segment_rects(bounds, total, &segments);
        assert_eq!(rects.len(), seg_count);
        for (i, sr) in rects.iter().enumerate() {
            assert!(
                sr.rect.x >= bounds.x
                    && sr.rect.right() <= bounds.right() + 0.01
                    && sr.rect.y >= bounds.y
                    && sr.rect.bottom() <= bounds.bottom() + 0.01,
                "segment {i} out of bounds: {:?} vs {:?}",
                sr.rect,
                bounds
            );
            if i > 0 {
                assert!(
                    sr.rect.x >= rects[i - 1].rect.right() - 0.01,
                    "segment {i} overlapped previous: prev={:?} cur={:?}",
                    rects[i - 1].rect,
                    sr.rect
                );
            }
        }

        let mut draw_list = DrawList::new();
        bar.build_http_draw_list(bounds, total, &segments, &palette, &mut draw_list);
        assert!(!draw_list.commands().is_empty());
        assert!(draw_list.commands().iter().any(|c| matches!(
            c,
            DrawCommand::FillRoundedRect { color, .. } if color.token == ColorToken::ProgressBarTrack
        )));
        assert!(draw_list.commands().iter().any(|c| matches!(
            c,
            DrawCommand::StrokeRoundedRect { color, .. } if color.token == ColorToken::ProgressBarBorder
        )));
        let marker_count = draw_list
            .commands()
            .iter()
            .filter(|c| matches!(
                c,
                DrawCommand::DrawLine { stroke_width, color, .. }
                    if (*stroke_width - 1.5).abs() < 0.01 && color.token == ColorToken::SegmentMapMarker
            ))
            .count();
        assert_eq!(marker_count, seg_count);
    }

    // Verify classify_http_segment_state handles SegmentTable & FtpDownloader real labels
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Completed.".to_string(),
                ..Default::default()
            },
            1.0
        ),
        SegmentVisualState::Completed
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Done".to_string(),
                ..Default::default()
            },
            0.0
        ),
        SegmentVisualState::Completed
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Receiving data...".to_string(),
                ..Default::default()
            },
            0.25
        ),
        SegmentVisualState::Active
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "FTP Receiving...".to_string(),
                ..Default::default()
            },
            0.0
        ),
        SegmentVisualState::Active
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Connecting...".to_string(),
                ..Default::default()
            },
            0.0
        ),
        SegmentVisualState::Active
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Paused".to_string(),
                ..Default::default()
            },
            0.4
        ),
        SegmentVisualState::Paused
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Disconnect.".to_string(),
                ..Default::default()
            },
            0.1
        ),
        SegmentVisualState::Error
    );
    assert_eq!(
        classify_http_segment_state(
            &SegmentChunk {
                segment_state: "Error".to_string(),
                ..Default::default()
            },
            0.0
        ),
        SegmentVisualState::Error
    );

    // 512-bucket BitTorrent piece bitmap (across <512, ==512, and >512 pieces)
    for piece_count in [64usize, 512, 2048] {
        let pieces: Vec<PieceState> = (0..piece_count)
            .map(|i| match i % 4 {
                0 => PieceState::Completed,
                1 => PieceState::Active,
                2 => PieceState::Available,
                _ => PieceState::Missing,
            })
            .collect();
        let downsampled = SegmentMapBar::downsample_pieces_to_512(&pieces);
        assert_eq!(downsampled.len(), TORRENT_BITMAP_BUCKETS);

        let bucket_rects = bar.compute_torrent_bucket_rects(bounds, &pieces);
        assert!(!bucket_rects.is_empty());
        assert!(bucket_rects.len() <= TORRENT_BITMAP_BUCKETS);
        for (i, br) in bucket_rects.iter().enumerate() {
            assert!(
                br.rect.x >= bounds.x
                    && br.rect.right() <= bounds.right() + 0.01
                    && br.rect.y >= bounds.y
                    && br.rect.bottom() <= bounds.bottom() + 0.01,
                "torrent bucket {i} out of bounds: {:?}",
                br.rect
            );
            if i > 0 {
                assert!(
                    br.rect.x >= bucket_rects[i - 1].rect.right() - 0.01,
                    "torrent bucket {i} overlapped previous: prev={:?} cur={:?}",
                    bucket_rects[i - 1].rect,
                    br.rect
                );
            }
        }

        let mut draw_list = DrawList::new();
        bar.build_torrent_draw_list(bounds, &pieces, &palette, &mut draw_list);
        assert!(!draw_list.commands().is_empty());
    }
}

#[test]
fn sparkline_120_ring_buffer_peak_scaling_and_units() {
    let mut spark = SpeedSparkline::new(SpeedUnit::MegaBytesPerSec);
    assert_eq!(spark.capacity(), SPARKLINE_SAMPLE_CAPACITY);
    assert_eq!(spark.len(), 0);

    // Push 150 samples; oldest 30 must be evicted, latest 120 retained
    for i in 1..=150 {
        let bps = (i as f64) * 100_000.0;
        spark.push_sample(bps);
    }
    assert_eq!(spark.len(), 120);
    let samples = spark.samples_chronological();
    assert_eq!(samples.len(), 120);
    assert!((samples[0] - 31.0 * 100_000.0).abs() < 1e-6);
    assert!((samples[119] - 150.0 * 100_000.0).abs() < 1e-6);
    assert!((spark.peak_bps() - 15_000_000.0).abs() < 1e-6);

    let mbps_label = spark.format_peak_label();
    assert!(
        mbps_label.contains("MB/s"),
        "expected MB/s peak label, got {mbps_label}"
    );

    assert_eq!(spark.toggle_unit(), SpeedUnit::MegaBitsPerSec);
    let bits_label = spark.format_peak_label();
    assert!(
        bits_label.contains("Mbps"),
        "expected Mbps peak label, got {bits_label}"
    );

    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let bounds = RectF::new(10.0, 10.0, 420.0, 140.0);
    let mut draw_list = DrawList::new();
    spark.build_draw_list(bounds, &palette, &mut draw_list);

    let has_polyline = draw_list
        .commands()
        .iter()
        .any(|c| matches!(c, DrawCommand::DrawPolyline { .. }));
    let has_polygon = draw_list
        .commands()
        .iter()
        .any(|c| matches!(c, DrawCommand::FillPolygon { .. }));
    assert!(has_polyline);
    assert!(has_polygon);
    assert!(draw_list.contains_text(&bits_label));
}

#[test]
fn tab_strip_single_row_no_click_bounce_and_keyboard_nav() {
    let items = vec![
        TabItem::new("status", "Download status"),
        TabItem::new("limiter", "Speed Limiter"),
        TabItem::new("completion", "Options on completion"),
        TabItem::new("files", "Files"),
        TabItem::new("peers", "Peers"),
        TabItem::new("trackers", "Trackers"),
    ];
    let mut strip = TabStrip::new(items);
    let wide_bounds = RectF::new(0.0, 0.0, 760.0, 34.0);
    strip.layout(wide_bounds, 1.0).expect("layout tab strip");
    assert!(!strip.is_overflowing());

    let initial_rects = strip.tab_rects().to_vec();
    let initial_ids: Vec<String> = strip.tabs().iter().map(|t| t.id.clone()).collect();
    // Single-row invariant: every tab has identical y and height
    for r in &initial_rects {
        assert!((r.y - initial_rects[0].y).abs() < 0.01);
        assert!((r.height - initial_rects[0].height).abs() < 0.01);
    }

    // Click tabs in reverse order: order and rects must NEVER swap/bounce
    for idx in [5usize, 2, 4, 0, 3, 1] {
        let target_rect = initial_rects[idx];
        let hit = strip.click(
            target_rect.x + target_rect.width * 0.5,
            target_rect.y + target_rect.height * 0.5,
            wide_bounds,
        );
        assert_eq!(hit, Some(idx));
        assert_eq!(strip.selected_index(), idx);
        let cur_ids: Vec<String> = strip.tabs().iter().map(|t| t.id.clone()).collect();
        assert_eq!(cur_ids, initial_ids);
        assert_eq!(strip.tab_rects(), initial_rects.as_slice());
    }

    // Keyboard navigation: Home, Right, Left, End
    assert!(strip.handle_key(TabNavKey::Home, wide_bounds));
    assert_eq!(strip.selected_index(), 0);
    assert!(strip.handle_key(TabNavKey::Right, wide_bounds));
    assert_eq!(strip.selected_index(), 1);
    assert!(strip.handle_key(TabNavKey::End, wide_bounds));
    assert_eq!(strip.selected_index(), 5);
    assert!(strip.handle_key(TabNavKey::Left, wide_bounds));
    assert_eq!(strip.selected_index(), 4);

    // Narrow bounds trigger single-row horizontal overflow with scroll arrows
    let narrow_bounds = RectF::new(0.0, 0.0, 260.0, 34.0);
    strip
        .layout(narrow_bounds, 1.0)
        .expect("layout narrow strip");
    assert!(strip.is_overflowing());
    assert!(strip.handle_key(TabNavKey::End, narrow_bounds));
    assert!(strip.scroll_offset_x() > 0.0);
}

#[test]
fn ribbon_and_sidebar_taffy_layout_non_overlapping_hitboxes() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);

    // RibbonBar: 11 toolbar buttons + split dropdown on Queues
    let mut ribbon = RibbonBar::new();
    assert_eq!(RibbonActionId::ALL.len(), 11);
    ribbon.set_queues(&[
        QueueSummaryView {
            queue_name: "Main Download Queue".to_string(),
            is_running: true,
            max_concurrent_files: 4,
            total_items: 10,
            active_items: 2,
            queued_items: 5,
            paused_items: 1,
            completed_items: 2,
            error_items: 0,
            enable_scheduled_start: false,
            start_time_hhmm: "00:00".to_string(),
            enable_scheduled_stop: false,
            stop_time_hhmm: "06:00".to_string(),
            enable_periodic_sync: false,
        },
        QueueSummaryView {
            queue_name: "Night Queue".to_string(),
            is_running: false,
            max_concurrent_files: 2,
            total_items: 3,
            active_items: 0,
            queued_items: 3,
            paused_items: 0,
            completed_items: 0,
            error_items: 0,
            enable_scheduled_start: true,
            start_time_hhmm: "01:00".to_string(),
            enable_scheduled_stop: true,
            stop_time_hhmm: "06:00".to_string(),
            enable_periodic_sync: false,
        },
    ]);
    let ribbon_bounds = RectF::new(0.0, 0.0, 1280.0, 72.0);
    ribbon.layout(ribbon_bounds, 1.0).expect("ribbon layout");
    assert!(!any_hitboxes_overlap(ribbon.hitboxes()));

    // Verify all 11 primary actions + Queues split dropdown exist and hit-test cleanly
    for action in RibbonActionId::ALL {
        let primary_box = ribbon
            .hitboxes()
            .iter()
            .find(|h| h.tag == RibbonHit::Primary(action))
            .expect("missing primary ribbon hitbox");
        assert_eq!(
            ribbon.hit_test(
                primary_box.rect.x + primary_box.rect.width * 0.5,
                primary_box.rect.y + primary_box.rect.height * 0.5,
            ),
            Some(RibbonHit::Primary(action))
        );
    }
    let start_split = ribbon
        .hitboxes()
        .iter()
        .find(|h| h.tag == RibbonHit::SplitDropdown(RibbonActionId::StartQueue))
        .expect("missing StartQueue split dropdown hitbox");
    assert_eq!(
        ribbon.hit_test(
            start_split.rect.x + start_split.rect.width * 0.5,
            start_split.rect.y + start_split.rect.height * 0.5,
        ),
        Some(RibbonHit::SplitDropdown(RibbonActionId::StartQueue))
    );
    let stop_split = ribbon
        .hitboxes()
        .iter()
        .find(|h| h.tag == RibbonHit::SplitDropdown(RibbonActionId::StopQueue))
        .expect("missing StopQueue split dropdown hitbox");
    assert_eq!(
        ribbon.hit_test(
            stop_split.rect.x + stop_split.rect.width * 0.5,
            stop_split.rect.y + stop_split.rect.height * 0.5,
        ),
        Some(RibbonHit::SplitDropdown(RibbonActionId::StopQueue))
    );

    let mut draw_list = DrawList::new();
    ribbon
        .build_draw_list(ribbon_bounds, &palette, &mut draw_list)
        .expect("ribbon draw list");
    assert!(draw_list.contains_text("Add URL"));
    assert!(draw_list.contains_text("Delete Completed"));
    assert!(draw_list.contains_text("Start Queue"));
    assert!(draw_list.contains_text("Stop Queue"));
    assert!(draw_list.contains_text("Tell a Friend"));
    assert!(draw_list.commands().iter().any(|c| matches!(
        c,
        DrawCommand::StrokePolylineGradient { .. } | DrawCommand::StrokeEllipseGradient { .. }
    )));

    ribbon.toggle_dropdown(RibbonActionId::StartQueue);
    draw_list.clear();
    ribbon
        .build_draw_list(ribbon_bounds, &palette, &mut draw_list)
        .expect("ribbon open StartQueue dropdown draw list");
    assert!(draw_list.contains_text("Main Download Queue"));
    ribbon.close_dropdown();

    // TransfersSidebar: 11 v1.2.4 category/filter pills + LocalStorageCard
    let mut sidebar = TransfersSidebar::new();
    assert_eq!(SidebarFilterId::ALL.len(), 11);
    let snap = UiSnapshot {
        items: (0..22).map(make_row).collect(),
        total_count: 22,
        active_count: 8,
        queued_count: 3,
        paused_count: 4,
        completed_count: 4,
        error_count: 3,
        free_disk_bytes: 120 * 1024 * 1024 * 1024,
        ..Default::default()
    };
    sidebar.update_from_snapshot(&snap);
    sidebar.set_storage_stats(
        380 * 1024 * 1024 * 1024,
        500 * 1024 * 1024 * 1024,
        120 * 1024 * 1024 * 1024,
        "Speed: Unlimited",
    );

    let sidebar_bounds = RectF::new(0.0, 72.0, 224.0, 600.0);
    sidebar.layout(sidebar_bounds, 1.0).expect("sidebar layout");
    assert!(!any_hitboxes_overlap(sidebar.hitboxes()));
    assert_eq!(sidebar.count(SidebarFilterId::AllDownloads), 22);
    assert!(sidebar.storage_card().card_rect.bottom() <= sidebar_bounds.bottom() + 0.01);

    for filter in SidebarFilterId::ALL {
        let pill = sidebar
            .hitboxes()
            .iter()
            .find(|h| h.tag == SidebarHit::Filter(filter))
            .expect("missing sidebar pill hitbox");
        assert_eq!(
            sidebar.hit_test(
                pill.rect.x + pill.rect.width * 0.5,
                pill.rect.y + pill.rect.height * 0.5,
            ),
            Some(SidebarHit::Filter(filter))
        );
    }

    draw_list.clear();
    sidebar
        .build_draw_list(sidebar_bounds, &palette, &mut draw_list)
        .expect("sidebar draw list");
    assert!(draw_list.contains_text("All Downloads (22)"));
    assert!(draw_list.contains_text("Scheduled ("));
    assert!(draw_list.contains_text("Torrents ("));
    assert!(draw_list.contains_text("Local Storage"));
}

#[test]
fn text_input_and_form_primitives_utf8_selection_clipboard_password() {
    let mut clip = MemoryClipboard::default();
    let mut input = TextInput::new("url_input").with_placeholder("Enter URL...");
    input.set_focused(true);

    // Insert UTF-8 multi-byte text (ASCII + Bengali + emoji)
    input.insert_str("https://বাংলা.example/🚀");
    assert_eq!(input.text(), "https://বাংলা.example/🚀");
    assert!(input.text().is_char_boundary(input.cursor()));

    // Move left across emoji & Bengali boundaries without panicking
    input.move_left(true); // selects 🚀
    assert_eq!(input.selected_text(), "🚀");
    input.backspace();
    assert_eq!(input.text(), "https://বাংলা.example/");

    // Copy/Cut/Paste/SelectAll round-trip
    input.select_all();
    assert!(input.handle_key(TextInputKey::Copy, false, &mut clip));
    assert_eq!(clip.text(), "https://বাংলা.example/");

    input.move_home(false);
    input.move_right(true); // 'h'
    input.delete();
    assert_eq!(input.text(), "ttps://বাংলা.example/");

    input.select_all();
    assert!(input.handle_key(TextInputKey::Paste, false, &mut clip));
    assert_eq!(input.text(), "https://বাংলা.example/");

    // Password masking (•) and clipboard refusal on masked field
    let mut pw = TextInput::new("pw_input").with_password_mode(true);
    pw.insert_str("s3cr3tবাংলা");
    let masked: String = pw.display_text().into_owned();
    assert_eq!(masked.chars().count(), "s3cr3tবাংলা".chars().count());
    assert!(masked.chars().all(|c| c == '•'));
    pw.select_all();
    assert!(pw.copy_selection().is_none());
    assert!(pw.cut_selection().is_none());

    // Core form primitives: Button, Checkbox, Dropdown, Slider, ModalDialogFrame
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let mut draw_list = DrawList::new();
    let btn = Button::new("ok_btn", "Start Download", ButtonVariant::Primary);
    btn.build_draw_list(
        RectF::new(10.0, 10.0, 140.0, 32.0),
        &palette,
        &mut draw_list,
    );

    let mut chk = Checkbox::new("chk_auto", "Auto-start", false);
    chk.toggle();
    assert!(chk.checked);
    chk.build_draw_list(
        RectF::new(10.0, 50.0, 160.0, 24.0),
        &palette,
        &mut draw_list,
    );

    let mut dd = Dropdown::new(
        "queue_dd",
        vec!["Main Download Queue".into(), "Night Queue".into()],
    );
    dd.select(Some(1));
    assert_eq!(dd.selected_text(), Some("Night Queue"));
    dd.build_draw_list(
        RectF::new(10.0, 82.0, 200.0, 28.0),
        &palette,
        &mut draw_list,
    );

    let mut slider = Slider::new("conn_slider", 1.0, 32.0, 1.0, 8.0);
    slider.set_value(100.0);
    assert_eq!(slider.value(), 32.0);
    slider.build_draw_list(
        RectF::new(10.0, 120.0, 200.0, 24.0),
        &palette,
        &mut draw_list,
    );

    let modal = ModalDialogFrame::new(
        "Add New Download",
        vec![
            Button::new("cancel", "Cancel", ButtonVariant::Secondary),
            btn,
        ],
    );
    modal
        .build_draw_list(
            RectF::new(40.0, 40.0, 520.0, 340.0),
            &palette,
            &mut draw_list,
        )
        .expect("modal dialog layout & draw");
    assert!(draw_list.contains_text("Add New Download"));
}

#[test]
fn render_draw_list_live_d2d_warp_and_uia_provider() {
    let warp_mgr = D2dDeviceManager::new(true).expect("WARP D2D device manager");
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let win = ChromeWindow::new(
        ChromeWindowConfig {
            title: "Widget Render Smoke Test".to_string(),
            width_dip: 1280.0,
            height_dip: 720.0,
            visible: false,
            ..Default::default()
        },
        palette.clone(),
    )
    .expect("hidden ChromeWindow");
    let target = warp_mgr
        .create_hwnd_target(win.hwnd(), 1280, 720, 96.0)
        .expect("HwndRenderTarget");

    let mut brushes = BrushCache::new();
    let mut fonts = FontCache::from_device(&warp_mgr);
    let mut draw_list = DrawList::new();

    let mut ribbon = RibbonBar::new();
    ribbon
        .build_draw_list(
            RectF::new(0.0, 32.0, 1280.0, 72.0),
            &palette,
            &mut draw_list,
        )
        .expect("ribbon draw list");

    let mut sidebar = TransfersSidebar::new();
    sidebar
        .build_draw_list(
            RectF::new(0.0, 104.0, 224.0, 616.0),
            &palette,
            &mut draw_list,
        )
        .expect("sidebar draw list");

    let rows: Vec<DownloadRowView> = (0..50).map(make_row).collect();
    let mut grid = VirtualGrid::new();
    grid.sync_rows(&rows);
    grid.build_draw_list(
        &rows,
        RectF::new(224.0, 104.0, 1056.0, 450.0),
        &palette,
        &mut draw_list,
    );

    let mut spark = SpeedSparkline::new(SpeedUnit::MegaBytesPerSec);
    for i in 1..=30 {
        spark.push_sample(i as f64 * 250_000.0);
    }
    spark.build_draw_list(
        RectF::new(224.0, 560.0, 500.0, 140.0),
        &palette,
        &mut draw_list,
    );

    let seg_bar = SegmentMapBar::new();
    let segs = vec![
        SegmentChunk {
            segment_index: 1,
            start_byte: 0,
            end_byte: 499_999,
            downloaded_bytes: 500_000,
            segment_state: "Completed.".to_string(),
            ..Default::default()
        },
        SegmentChunk {
            segment_index: 2,
            start_byte: 500_000,
            end_byte: 999_999,
            downloaded_bytes: 250_000,
            segment_state: "Receiving data...".to_string(),
            ..Default::default()
        },
    ];
    draw_list.fill_rounded_rect_horizontal_gradient(
        RectF::new(736.0, 524.0, 320.0, 22.0),
        3.0,
        ColorToken::ProgressBarGradStart,
        ColorToken::ProgressBarGradEnd,
    );
    seg_bar.build_http_draw_list(
        RectF::new(736.0, 560.0, 520.0, 24.0),
        1_000_000,
        &segs,
        &palette,
        &mut draw_list,
    );

    let mut tabs = TabStrip::new(vec![
        TabItem::new("status", "Download status"),
        TabItem::new("peers", "Peers"),
    ]);
    tabs.build_draw_list(
        RectF::new(736.0, 600.0, 520.0, 32.0),
        &palette,
        &mut draw_list,
    )
    .expect("tabs draw list");

    let mut input = TextInput::new("search").with_placeholder("Search...");
    input.insert_str("ubuntu.iso");
    input.build_draw_list(
        RectF::new(736.0, 644.0, 300.0, 30.0),
        &palette,
        &mut draw_list,
    );

    target.begin_draw();
    target.clear(palette.color(ColorToken::BackgroundMain));
    render_draw_list(
        &draw_list,
        warp_mgr.device_context(),
        &mut brushes,
        &mut fonts,
        &palette,
    )
    .expect("render_draw_list on WARP must succeed");
    let hr = target
        .end_draw_and_present(0)
        .expect("end_draw_and_present");
    assert!(hr.is_ok(), "WARP present failed: 0x{:08X}", hr.0 as u32);

    // UIA Tree + Live COM IRawElementProviderSimple verification
    let mut tree = UiaTreeSnapshot::new();
    tree.push_node(UiaNodeInfo {
        automation_id: "ribbon_add_url".to_string(),
        name: "Add URL".to_string(),
        control_type: UiaControlType::Button,
        bounds: RectF::new(10.0, 36.0, 72.0, 60.0),
        is_enabled: true,
        is_keyboard_focusable: true,
        has_keyboard_focus: false,
        value: Some("https://example.com".to_string()),
        toggle_state: None,
        is_selected: None,
        children: Vec::new(),
    });
    tree.push_node(UiaNodeInfo {
        automation_id: "chk_auto".to_string(),
        name: "Auto-start".to_string(),
        control_type: UiaControlType::CheckBox,
        bounds: RectF::new(10.0, 110.0, 120.0, 24.0),
        is_enabled: true,
        is_keyboard_focusable: true,
        has_keyboard_focus: false,
        value: None,
        toggle_state: Some(UiaToggleState::On),
        is_selected: None,
        children: Vec::new(),
    });

    assert_eq!(
        tree.find_by_automation_id("ribbon_add_url")
            .map(|n| n.name.as_str()),
        Some("Add URL")
    );
    assert_eq!(
        tree.hit_test(20.0, 120.0).map(|n| n.automation_id.as_str()),
        Some("chk_auto")
    );

    let btn_provider: IRawElementProviderSimple = UiaNodeProvider::new_root(
        win.hwnd(),
        tree.find_by_automation_id("ribbon_add_url")
            .expect("node")
            .clone(),
    )
    .into();

    unsafe {
        // Root provider HostRawElementProvider resolves via UiaHostProviderFromHwnd;
        // GetPatternProvider returns S_OK + null when pattern is unsupported.
        let host = btn_provider
            .HostRawElementProvider()
            .expect("root provider must resolve HWND host");
        assert!(!host.as_raw().is_null());

        let mut null_pat: *mut c_void = std::ptr::dangling_mut();
        let hr_pat = (btn_provider.vtable().GetPatternProvider)(
            btn_provider.as_raw(),
            UIA_PATTERN_ID(10000),
            &mut null_pat,
        );
        assert_eq!(hr_pat, S_OK);
        assert!(null_pat.is_null());

        let hr_pat_null_out = (btn_provider.vtable().GetPatternProvider)(
            btn_provider.as_raw(),
            UIA_PATTERN_ID(10000),
            std::ptr::null_mut(),
        );
        assert_eq!(hr_pat_null_out, E_POINTER);

        let mut ct_var = btn_provider
            .GetPropertyValue(UIA_ControlTypePropertyId)
            .expect("ControlType");
        assert_eq!(ct_var.Anonymous.Anonymous.vt, VT_I4);
        assert_eq!(
            ct_var.Anonymous.Anonymous.Anonymous.lVal,
            UIA_ButtonControlTypeId.0
        );
        let _ = VariantClear(&mut ct_var);

        let mut name_var = btn_provider
            .GetPropertyValue(UIA_NamePropertyId)
            .expect("Name");
        assert_eq!(name_var.Anonymous.Anonymous.vt, VT_BSTR);
        assert_eq!(
            name_var.Anonymous.Anonymous.Anonymous.bstrVal.to_string(),
            "Add URL"
        );
        let _ = VariantClear(&mut name_var);

        let mut aid_var = btn_provider
            .GetPropertyValue(UIA_AutomationIdPropertyId)
            .expect("AutomationId");
        assert_eq!(aid_var.Anonymous.Anonymous.vt, VT_BSTR);
        assert_eq!(
            aid_var.Anonymous.Anonymous.Anonymous.bstrVal.to_string(),
            "ribbon_add_url"
        );
        let _ = VariantClear(&mut aid_var);

        let mut en_var = btn_provider
            .GetPropertyValue(UIA_IsEnabledPropertyId)
            .expect("IsEnabled");
        assert_eq!(en_var.Anonymous.Anonymous.vt, VT_BOOL);
        assert!(en_var.Anonymous.Anonymous.Anonymous.boolVal.as_bool());
        let _ = VariantClear(&mut en_var);

        let mut val_var = btn_provider
            .GetPropertyValue(UIA_ValueValuePropertyId)
            .expect("Value");
        assert_eq!(val_var.Anonymous.Anonymous.vt, VT_BSTR);
        assert_eq!(
            val_var.Anonymous.Anonymous.Anonymous.bstrVal.to_string(),
            "https://example.com"
        );
        let _ = VariantClear(&mut val_var);

        let mut rect_var = btn_provider
            .GetPropertyValue(UIA_BoundingRectanglePropertyId)
            .expect("BoundingRectangle");
        assert_eq!(rect_var.Anonymous.Anonymous.vt.0, VT_ARRAY.0 | VT_R8.0);
        let _ = VariantClear(&mut rect_var);
    }

    let chk_provider: IRawElementProviderSimple = UiaNodeProvider::new_child(
        tree.find_by_automation_id("chk_auto")
            .expect("chk node")
            .clone(),
    )
    .into();
    unsafe {
        // Child provider HostRawElementProvider MUST yield S_OK + NULL (not E_NOTIMPL / host hwnd).
        let mut child_host: *mut c_void = std::ptr::dangling_mut();
        let hr_host =
            (chk_provider.vtable().HostRawElementProvider)(chk_provider.as_raw(), &mut child_host);
        assert_eq!(hr_host, S_OK);
        assert!(child_host.is_null());

        let mut ct_var = chk_provider
            .GetPropertyValue(UIA_ControlTypePropertyId)
            .expect("CheckBox ControlType");
        assert_eq!(
            ct_var.Anonymous.Anonymous.Anonymous.lVal,
            UIA_CheckBoxControlTypeId.0
        );
        let _ = VariantClear(&mut ct_var);

        let mut tog_var = chk_provider
            .GetPropertyValue(UIA_ToggleToggleStatePropertyId)
            .expect("ToggleState");
        assert_eq!(tog_var.Anonymous.Anonymous.vt, VT_I4);
        assert_eq!(tog_var.Anonymous.Anonymous.Anonymous.lVal, ToggleState_On.0);
        let _ = VariantClear(&mut tog_var);
    }
}

#[test]
fn com_vtables_null_guards_enum_canonical_and_panic_catch() {
    let data_obj = create_hdrop_data_object(&[Path::new("C:\\Downloads\\ubuntu-26.04.iso")])
        .expect("CF_HDROP IDataObject");

    unsafe {
        // QueryInterface with null IID must return E_POINTER and zero non-null out pointer
        let mut qi_out: *mut c_void = std::ptr::dangling_mut();
        let hr_null_iid = (data_obj.vtable().base__.QueryInterface)(
            data_obj.as_raw(),
            std::ptr::null(),
            &mut qi_out,
        );
        assert_eq!(hr_null_iid, E_POINTER);
        assert!(qi_out.is_null());

        let hr_null_out = (data_obj.vtable().base__.QueryInterface)(
            data_obj.as_raw(),
            &windows::Win32::System::Com::IDataObject::IID,
            std::ptr::null_mut(),
        );
        assert_eq!(hr_null_out, E_POINTER);

        let mut unk_out: *mut c_void = std::ptr::null_mut();
        let hr_unk = (data_obj.vtable().base__.QueryInterface)(
            data_obj.as_raw(),
            &IUnknown::IID,
            &mut unk_out,
        );
        assert_eq!(hr_unk, S_OK);
        assert!(!unk_out.is_null());
        drop(IUnknown::from_raw(unk_out));

        // GetCanonicalFormatEtc: null pformatetcout -> E_POINTER; non-null copies input & clears ptd
        let mut fake_ptd = DVTARGETDEVICE::default();
        let fmt_in = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: &mut fake_ptd,
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        let hr_canon_null = (data_obj.vtable().GetCanonicalFormatEtc)(
            data_obj.as_raw(),
            &fmt_in,
            std::ptr::null_mut(),
        );
        assert_eq!(hr_canon_null, E_POINTER);

        let mut fmt_out: FORMATETC = std::mem::zeroed();
        let hr_canon =
            (data_obj.vtable().GetCanonicalFormatEtc)(data_obj.as_raw(), &fmt_in, &mut fmt_out);
        assert_eq!(hr_canon, DATA_S_SAMEFORMATETC);
        assert_eq!(fmt_out.cfFormat, CF_HDROP.0);
        assert_eq!(fmt_out.dwAspect, DVASPECT_CONTENT.0);
        assert!(fmt_out.ptd.is_null());

        // Null out-params on EnumFormatEtc / GetData -> E_POINTER
        assert_eq!(
            (data_obj.vtable().EnumFormatEtc)(
                data_obj.as_raw(),
                DATADIR_GET.0 as u32,
                std::ptr::null_mut(),
            ),
            E_POINTER
        );
        assert_eq!(
            (data_obj.vtable().GetData)(data_obj.as_raw(), &fmt_in, std::ptr::null_mut()),
            E_POINTER
        );

        // IEnumFORMATETC::Next strict COM semantics
        let enum_fmt = data_obj
            .EnumFormatEtc(DATADIR_GET.0 as u32)
            .expect("EnumFormatEtc");
        let mut yielded: FORMATETC = std::mem::zeroed();
        let mut fetched = 99u32;

        // celt == 0 zeroes *pceltfetched and returns S_OK without consuming the element
        let hr_zero = (enum_fmt.vtable().Next)(enum_fmt.as_raw(), 0, &mut yielded, &mut fetched);
        assert_eq!(hr_zero, S_OK);
        assert_eq!(fetched, 0);

        // null rgelt -> E_POINTER
        let hr_null_rgelt =
            (enum_fmt.vtable().Next)(enum_fmt.as_raw(), 1, std::ptr::null_mut(), &mut fetched);
        assert_eq!(hr_null_rgelt, E_POINTER);

        // celt > 1 with null pceltfetched -> E_INVALIDARG
        let hr_invalid =
            (enum_fmt.vtable().Next)(enum_fmt.as_raw(), 2, &mut yielded, std::ptr::null_mut());
        assert_eq!(hr_invalid, E_INVALIDARG);

        // Valid single-item fetch still succeeds after celt == 0 / invalid calls
        let hr_one = (enum_fmt.vtable().Next)(enum_fmt.as_raw(), 1, &mut yielded, &mut fetched);
        assert_eq!(hr_one, S_OK);
        assert_eq!(fetched, 1);
        assert_eq!(yielded.cfFormat, CF_HDROP.0);

        let hr_eof = (enum_fmt.vtable().Next)(enum_fmt.as_raw(), 1, &mut yielded, &mut fetched);
        assert_eq!(hr_eof, S_FALSE);
        assert_eq!(fetched, 0);

        // GridDropTarget::Drop catches panics inside callback instead of aborting across FFI
        let panicking_drop: IDropTarget = GridDropTarget::new(Arc::new(|_targets| {
            panic!("simulated panic in drop callback");
        }))
        .into();

        let mut drop_effect = DROPEFFECT_COPY;
        let hr_panic = (panicking_drop.vtable().Drop)(
            panicking_drop.as_raw(),
            data_obj.as_raw(),
            MODIFIERKEYS_FLAGS(0),
            POINTL { x: 16, y: 16 },
            &mut drop_effect,
        );
        assert_eq!(hr_panic, E_FAIL);
        assert_eq!(drop_effect, DROPEFFECT_NONE);

        // Null pdweffect on Drop -> E_POINTER
        let hr_drop_null = (panicking_drop.vtable().Drop)(
            panicking_drop.as_raw(),
            data_obj.as_raw(),
            MODIFIERKEYS_FLAGS(0),
            POINTL { x: 16, y: 16 },
            std::ptr::null_mut(),
        );
        assert_eq!(hr_drop_null, E_POINTER);

        // Normal Drop callback still works cleanly
        let received: Arc<Mutex<Vec<DroppedTarget>>> = Arc::new(Mutex::new(Vec::new()));
        let recv_clone = Arc::clone(&received);
        let ok_drop: IDropTarget = GridDropTarget::new(Arc::new(move |targets| {
            *recv_clone.lock().expect("lock") = targets;
        }))
        .into();
        let mut ok_effect = DROPEFFECT(0);
        let hr_ok = (ok_drop.vtable().Drop)(
            ok_drop.as_raw(),
            data_obj.as_raw(),
            MODIFIERKEYS_FLAGS(0),
            POINTL { x: 16, y: 16 },
            &mut ok_effect,
        );
        assert_eq!(hr_ok, S_OK);
        assert_eq!(ok_effect, DROPEFFECT_COPY);
        assert_eq!(received.lock().expect("lock").len(), 1);
    }
}

#[test]
fn virtual_grid_clamps_scroll_when_rows_shrink_and_become_empty() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let viewport = RectF::new(0.0, 0.0, 1280.0, 720.0);
    let rows_100k: Vec<DownloadRowView> = (0..100_000).map(make_row).collect();
    let rows_5: Vec<DownloadRowView> = (0..5).map(make_row).collect();

    let mut grid = VirtualGrid::new();
    grid.sync_rows(&rows_100k);
    grid.set_scroll_offset_y(10_000.0 * grid.row_height(), rows_100k.len(), viewport);
    assert!(grid.scroll_offset_y() > 300_000.0);

    // Filtering 100k rows down to 5 must clamp scroll_offset_y cleanly
    grid.sync_rows(&rows_5);
    assert_eq!(grid.scroll_offset_y(), 0.0);

    let mut draw_list = DrawList::new();
    grid.build_draw_list(&rows_5, viewport, &palette, &mut draw_list);
    assert_eq!(grid.last_rendered_range(), 0..5);
    assert!(draw_list.contains_text(&rows_5[0].file_name));
    assert!(draw_list.contains_text(&rows_5[4].file_name));

    // Hit-testing row 0 in viewport must succeed even if scroll had grown past 5 rows earlier
    assert_eq!(
        grid.hit_test(
            120.0,
            viewport.y + grid.header_height() + 10.0,
            viewport,
            rows_5.len(),
        ),
        Some(GridHitTarget::Row(0))
    );

    // Even if scroll was artificially large from a tiny viewport, expanding viewport clamps cleanly
    let tiny_viewport = RectF::new(0.0, 0.0, 1280.0, grid.header_height() + 40.0);
    grid.set_scroll_offset_y(100.0, rows_5.len(), tiny_viewport);
    assert!(grid.scroll_offset_y() > 0.0);
    // hit_test on large viewport uses clamped scroll even before build_draw_list
    assert_eq!(
        grid.hit_test(
            120.0,
            viewport.y + grid.header_height() + 10.0,
            viewport,
            rows_5.len(),
        ),
        Some(GridHitTarget::Row(0))
    );
    draw_list.clear();
    grid.build_draw_list(&rows_5, viewport, &palette, &mut draw_list);
    assert_eq!(grid.scroll_offset_y(), 0.0);
    assert_eq!(grid.last_rendered_range(), 0..5);

    // Shrinking rows to 0 clears selection & resets scroll offset to 0.0
    grid.select_all(rows_5.len());
    assert_eq!(grid.selected_count(), 5);
    grid.sync_rows(&[]);
    assert_eq!(grid.selected_count(), 0);
    assert_eq!(grid.scroll_offset_y(), 0.0);
    draw_list.clear();
    grid.build_draw_list(&[], viewport, &palette, &mut draw_list);
    assert_eq!(grid.last_rendered_range(), 0..0);
    assert_eq!(
        grid.hit_test(120.0, viewport.y + grid.header_height() + 10.0, viewport, 0),
        None
    );
}

#[test]
fn tab_strip_preserves_dpi_scale_on_click_and_navigation() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 150);
    assert!((palette.scale_factor() - 1.5).abs() < 1e-4);
    let bounds = RectF::new(0.0, 0.0, 640.0, 36.0);
    let mut tabs = TabStrip::new(vec![
        TabItem::new("status", "Download status"),
        TabItem::new("peers", "Peers"),
        TabItem::new("trackers", "Trackers"),
    ]);

    let mut draw_list = DrawList::new();
    tabs.build_draw_list(bounds, &palette, &mut draw_list)
        .expect("tab strip 1.5x build");
    assert!((tabs.last_scale() - 1.5).abs() < 1e-4);
    let rects_before = tabs.tab_rects().to_vec();

    // Click center of second tab
    let second_center = rects_before[1].center();
    assert_eq!(
        tabs.click(second_center.x, second_center.y, bounds),
        Some(1)
    );
    assert_eq!(tabs.selected_index(), 1);
    assert!((tabs.last_scale() - 1.5).abs() < 1e-4);
    assert_eq!(tabs.tab_rects(), rects_before.as_slice());

    // Keyboard navigation preserves scale too
    assert!(tabs.handle_key(TabNavKey::Right, bounds));
    assert_eq!(tabs.selected_index(), 2);
    assert!((tabs.last_scale() - 1.5).abs() < 1e-4);
    assert_eq!(tabs.tab_rects(), rects_before.as_slice());
}

#[test]
fn multiline_tab_strip_swaps_active_row_no_scroll_arrows_and_hover() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let titles = [
        ("opt_general", "General"),
        ("opt_file_types", "File types"),
        ("opt_save_to", "Save to"),
        ("opt_downloads", "Downloads"),
        ("opt_connection", "Connection"),
        ("opt_proxy_socks", "Proxy / Socks"),
        ("opt_sites_logins", "Sites Logins"),
        ("opt_dial_up_vpn", "Dial Up / VPN"),
        ("opt_sounds", "Sounds"),
        ("opt_debrid_vault", "Debrid & Vault"),
        ("opt_updates_p2p", "Updates & P2P"),
    ];
    let items: Vec<TabItem> = titles
        .iter()
        .map(|(id, title)| TabItem::new(*id, *title))
        .collect();
    let mut strip = TabStrip::new(items).with_multiline_split(Some(6));
    assert_eq!(strip.multiline_split_index(), Some(6));

    let bounds = RectF::new(12.0, 8.0, 656.0, 56.0);
    strip.layout(bounds, 1.0).expect("multiline layout");
    assert!(
        !strip.is_overflowing(),
        "multiline tab strip never scrolls horizontally"
    );

    // Selected index 0 (Row A: 0..=5) sits on BOTTOM row directly touching content frame;
    // Row B (6..=10) sits on TOP row above it.
    let rects_row_a = strip.tab_rects().to_vec();
    assert_eq!(rects_row_a.len(), 11);
    for r in &rects_row_a[0..6] {
        assert!(
            (r.y - (bounds.y + 28.0)).abs() < 0.5 && r.bottom() <= bounds.bottom() + 0.5,
            "Row A must sit cleanly inside bottom row of bounds {bounds:?}, got {r:?}"
        );
        assert!((r.height - 28.0).abs() < 0.2);
    }
    for r in &rects_row_a[6..11] {
        assert!(
            (r.y - bounds.y).abs() < 0.2,
            "Row B should sit on top row: {r:?}"
        );
        assert!((r.height - 28.0).abs() < 0.2);
    }

    // Hover inactive tab 8 ("Sounds", currently on top row) without changing selection
    let sounds_center = rects_row_a[8].center();
    assert!(strip.update_hover(sounds_center.x, sounds_center.y, bounds));
    assert_eq!(strip.hovered_index(), Some(8));
    assert_eq!(strip.selected_index(), 0);

    // Clicking tab 8 ("Sounds") swaps Row B to BOTTOM row and moves Row A to TOP row,
    // without mutating self.tabs order!
    assert_eq!(
        strip.click(sounds_center.x, sounds_center.y, bounds),
        Some(8)
    );
    assert_eq!(strip.selected_index(), 8);
    assert_eq!(strip.tabs()[0].title, "General");
    assert_eq!(strip.tabs()[8].title, "Sounds");
    let rects_row_b = strip.tab_rects().to_vec();
    for r in &rects_row_b[6..11] {
        assert!(
            (r.y - (bounds.y + 28.0)).abs() < 0.5 && r.bottom() <= bounds.bottom() + 0.5,
            "Row B must swap cleanly inside bottom row of bounds {bounds:?}, got {r:?}"
        );
    }
    for r in &rects_row_b[0..6] {
        assert!(
            (r.y - bounds.y).abs() < 0.2,
            "Row A must move to top when Row B is active: {r:?}"
        );
    }

    // Clicking "Save to" (tab 2, now on top row) swaps Row A back to BOTTOM row
    let saveto_center = rects_row_b[2].center();
    assert_eq!(
        strip.click(saveto_center.x, saveto_center.y, bounds),
        Some(2)
    );
    assert_eq!(strip.selected_index(), 2);
    assert!(strip.tab_rects()[2].y >= bounds.y + 27.0);

    let mut dl = DrawList::new();
    strip
        .build_draw_list(bounds, &palette, &mut dl)
        .expect("draw multiline strip");
    assert!(!dl.contains_text("<") && !dl.contains_text(">"));
    assert!(dl.contains_text("Updates & P2P"));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRect { color, .. } if color.token == ColorToken::TabActiveUnderline
    )));
}

#[test]
fn v124_controls_checked_list_box_group_box_banner_upward_dropdown_and_modal_chrome() {
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let mut dl = DrawList::new();

    // CheckedListBox: 17 items, 4 visible rows, scroll + toggle + hover + scrollbar track
    let items: Vec<(String, bool)> = (0..17)
        .map(|i| (format!("Browser {i:02}"), i >= 2))
        .collect();
    let mut clb = CheckedListBox::new("clb", items, 4);
    assert_eq!(clb.max_scroll(), 13);
    let clb_rect = RectF::new(20.0, 20.0, 320.0, 78.0);
    // Toggle visible row 0 -> Browser 00 becomes true
    assert!(clb.handle_click(clb_rect, clb_rect.x + 24.0, clb_rect.y + 10.0));
    assert!(clb.items[0].1);
    // Scroll down 5 rows, then toggle visible row 0 -> Browser 05 toggles false
    assert!(clb.scroll_by(5));
    assert_eq!(clb.scroll_offset, 5);
    assert!(clb.update_hover(clb_rect, clb_rect.x + 24.0, clb_rect.y + 10.0));
    assert_eq!(clb.hovered_index, Some(5));
    assert!(clb.handle_click(clb_rect, clb_rect.x + 24.0, clb_rect.y + 10.0));
    assert!(!clb.items[5].1);
    // Click scrollbar lower track to page down cleanly
    assert!(clb.handle_click(clb_rect, clb_rect.right() - 5.0, clb_rect.bottom() - 4.0));
    assert_eq!(clb.scroll_offset, 9);
    clb.build_draw_list(clb_rect, &palette, &mut dl);
    assert!(dl.contains_text("Browser 09"));
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRoundedRect { color, .. } if color.token == ColorToken::CheckboxCheckedFill
    )));

    // Section banner & notched GroupBox
    dl.clear();
    draw_section_banner(
        &mut dl,
        RectF::new(20.0, 110.0, 500.0, 24.0),
        "Browser/System Integration",
        &palette,
    );
    draw_group_box(
        &mut dl,
        RectF::new(20.0, 140.0, 500.0, 166.0),
        "Capture downloads from the following browsers:",
        &palette,
    );
    assert!(dl.contains_text("Browser/System Integration"));
    assert!(dl.contains_text("Capture downloads from the following browsers:"));

    // Upward Dropdown + ComboArrowBg triangle + item selection
    let mut dd = Dropdown::new("lang", vec!["en - English".into(), "bn - বাংলা".into()])
        .with_open_upward(true)
        .with_item_height(21.0);
    let dd_rect = RectF::new(20.0, 340.0, 180.0, 24.0);
    dd.toggle_open();
    let list_rect = dd.option_list_rect(dd_rect).expect("open upward rect");
    assert!(list_rect.bottom() <= dd_rect.y);
    dl.clear();
    dd.build_draw_list(dd_rect, &palette, &mut dl);
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRect { color, .. } if color.token == ColorToken::ComboArrowBg
    )));
    assert!(dl.contains_text("bn - বাংলা"));
    let (consumed, changed) = dd.handle_click(
        dd_rect,
        list_rect.center().x,
        list_rect.y + 2.0 + 21.0 * 1.5,
    );
    assert!(consumed && changed);
    assert_eq!(dd.selected_text(), Some("bn - বাংলা"));

    // ModalDialogFrame exact footer slice order, custom widths, Success button, [x] close rect
    let frame = ModalDialogFrame::new(
        "Configuration",
        vec![
            Button::new("opt_ok", "OK", ButtonVariant::Success).with_width(102.0),
            Button::new("opt_cancel", "Cancel", ButtonVariant::Secondary).with_width(102.0),
            Button::new("opt_help", "Help", ButtonVariant::Secondary).with_width(100.0),
        ],
    )
    .with_preferred_size(680.0, 560.0);
    let modal_bounds = RectF::new(0.0, 0.0, 680.0, 560.0);
    let (header_rect, _, _, btn_rects) =
        frame.layout_rects(modal_bounds, 1.0).expect("frame rects");
    assert_eq!(btn_rects.len(), 3);
    assert!((btn_rects[0].width - 102.0).abs() < 0.5);
    assert!((btn_rects[2].width - 100.0).abs() < 0.5);
    assert!(
        btn_rects[0].x < btn_rects[1].x && btn_rects[1].x < btn_rects[2].x,
        "footer buttons must render in exact slice order OK -> Cancel -> Help"
    );
    let close_rect = ModalDialogFrame::close_button_rect(header_rect);
    assert!(close_rect.right() <= header_rect.right());
    dl.clear();
    frame
        .build_draw_list(modal_bounds, &palette, &mut dl)
        .expect("build modal frame");
    assert!(
        dl.commands()
            .iter()
            .any(|c| matches!(c, DrawCommand::DrawAppLogo { .. }))
    );
    assert!(dl.commands().iter().any(|c| matches!(
        c,
        DrawCommand::FillRoundedRect { color, .. } if color.token == ColorToken::SuccessButtonFill
    )));
}
