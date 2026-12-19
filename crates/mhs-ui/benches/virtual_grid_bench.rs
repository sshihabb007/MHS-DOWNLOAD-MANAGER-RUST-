use criterion::{Criterion, black_box, criterion_group, criterion_main};
use mhs_core::models::DownloadStatus;
use mhs_storage::ThemeRegistry;
use mhs_ui::widgets::virtual_grid::VirtualGrid;
use mhs_ui::widgets::{DrawList, RectF};
use mhs_ui::{DownloadRowView, ThemePaletteRuntime};

fn make_bench_rows(count: usize) -> Vec<DownloadRowView> {
    (0..count)
        .map(|idx| {
            let status = match idx % 5 {
                0 => DownloadStatus::Downloading,
                1 => DownloadStatus::Completed,
                2 => DownloadStatus::Paused,
                3 => DownloadStatus::Queued,
                _ => DownloadStatus::Error,
            };
            let total_bytes = ((idx % 1024) + 1) as i64 * 1_048_576;
            let percent = ((idx * 13) % 100) as f64;
            let downloaded_bytes = ((total_bytes as f64) * (percent / 100.0)) as i64;
            let speed_bps = if status == DownloadStatus::Downloading {
                ((idx % 32) + 1) as f64 * 524_288.0
            } else {
                0.0
            };
            DownloadRowView {
                id: format!("bench-{idx:06}"),
                url: format!("https://cdn.example.invalid/item-{idx:06}.iso"),
                file_name: format!("ubuntu-26.04-desktop-{idx:06}.iso"),
                save_directory: "C:\\Users\\Bench\\Downloads".to_string(),
                category_name: "Programs".to_string(),
                queue_name: "Main Download Queue".to_string(),
                status,
                status_text: format!("{status:?}"),
                total_bytes,
                downloaded_bytes,
                percent,
                speed_bps,
                eta_seconds: 120,
                date_added: "2026-12-04 12:00:00".to_string(),
                last_try_date: "2026-12-04 12:00:00".to_string(),
                checksum_status: String::new(),
                expected_checksum: String::new(),
                computed_checksum: String::new(),
                sha256_hex: String::new(),
                is_active: status == DownloadStatus::Downloading,
                is_private: false,
                is_hls: false,
                is_torrent: false,
                is_ytdlp: false,
                is_gallery: false,
                resume_supported: true,
                max_connections: 8,
                use_item_speed_limit: false,
                item_speed_limit_kb: 0,
                server_ip: String::new(),
                server_country_code: String::new(),
                torrent_uploaded_bytes: 0,
                torrent_upload_speed_bps: 0.0,
                torrent_active_peers: 0,
                torrent_listen_port: 0,
                active_workers: 4,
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
        })
        .collect()
}

fn bench_virtual_grid_100k(c: &mut Criterion) {
    let rows = make_bench_rows(100_000);
    let palette =
        ThemePaletteRuntime::from_registry(&ThemeRegistry::default(), "Obsidian Dark", 100);
    let viewport = RectF::new(0.0, 0.0, 1280.0, 720.0);

    let mut grid = VirtualGrid::new();
    grid.sync_rows(&rows);
    let mut draw_list = DrawList::with_capacity(512, 16 * 1024, 256);

    // Warm up layout & reusable capacity before measuring steady-state frames
    grid.build_draw_list(&rows, viewport, &palette, &mut draw_list);

    let max_scroll =
        (rows.len() as f32 * grid.row_height() - (viewport.height - grid.header_height())).max(1.0);
    let mut scroll_y = 0.0f32;

    c.bench_function("virtual_grid_100k", |b| {
        b.iter(|| {
            scroll_y += 170.0;
            if scroll_y > max_scroll {
                scroll_y = 0.0;
            }
            grid.set_scroll_offset_y(scroll_y, rows.len(), viewport);
            draw_list.clear();
            grid.build_draw_list(
                black_box(&rows),
                black_box(viewport),
                black_box(&palette),
                &mut draw_list,
            );
            black_box(draw_list.commands().len());
        });
    });
}

criterion_group!(benches, bench_virtual_grid_100k);
criterion_main!(benches);
