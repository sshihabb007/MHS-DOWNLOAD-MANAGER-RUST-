use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::any;
use bytes::Bytes;
use futures_util::stream;
use mhs_core::checksum::{ChecksumAlgo, compute_reader_checksum};
use mhs_core::models::{AppConfig, DownloadDatabase, DownloadItem, SegmentChunk};
use mhs_net::{LoopbackPolicy, NetworkPolicyManager, NicBindingManager};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use mhs_engine::{
    AtomicSegmentSlot, BrowserRelayHub, DownloadPostProcessor, DynamicSegmentEngine,
    MAX_RELAY_CHUNK_BYTES, MAX_RELAY_SEEK_GAP_BYTES, OverlappedDiskPool, RelayChunkStatus,
    RelayJobRequest, SegmentTable, googlevideo_burst_slice_bytes, sanitize_googlevideo_url,
};

fn fixture_path(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("v1_2_4_compat")
        .join(rel)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn loopback_policy(cfg: AppConfig) -> Arc<NetworkPolicyManager> {
    let nic = Arc::new(NicBindingManager::new(""));
    NetworkPolicyManager::with_components(cfg, nic, LoopbackPolicy::AllowLoopbackLiteral)
}

fn parse_range_header(headers: &HeaderMap, total: usize) -> Option<(usize, usize)> {
    let raw = headers.get(http::header::RANGE)?.to_str().ok()?;
    let spec = raw.strip_prefix("bytes=")?;
    let (s_str, e_str) = spec.split_once('-')?;
    let start: usize = s_str.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if e_str.trim().is_empty() {
        total - 1
    } else {
        e_str.trim().parse::<usize>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

async fn start_axum_server(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

#[tokio::test]
async fn multi_segment_download_and_live_cas_work_stealing_verifies_sha256() {
    assert_eq!(std::mem::align_of::<AtomicSegmentSlot>(), 64);
    assert_eq!(std::mem::size_of::<AtomicSegmentSlot>(), 64);

    // Direct SegmentTable unit invariant check
    let unit_tbl = SegmentTable::new(Some(2 * 1024 * 1024), 2, 64, true);
    assert_eq!(unit_tbl.allocated_len(), 2);
    let stolen = unit_tbl
        .try_steal_half(64)
        .expect("512 KiB+ segment should bisect");
    assert_eq!(stolen, 2);
    let donor = unit_tbl.slot(0).unwrap();
    let child = unit_tbl.slot(2).unwrap();
    assert_eq!(child.start.load(Ordering::Acquire) % 4096, 0);
    assert_eq!(
        donor.end.load(Ordering::Acquire) + 1,
        child.start.load(Ordering::Acquire)
    );
    assert!(child.start.load(Ordering::Acquire) > donor.start.load(Ordering::Acquire) + 131_072);

    // Live HTTP multi-segment transfer with intentional slow upper segment to force live CAS work-stealing
    let payload_len = 2 * 1024 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new(
        (0..payload_len)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 7)) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&payload);

    #[derive(Clone)]
    struct StealState {
        data: Arc<Vec<u8>>,
        range_requests: Arc<AtomicUsize>,
    }

    let state = StealState {
        data: payload.clone(),
        range_requests: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            "/big.bin",
            any(
                |State(st): State<StealState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let range = parse_range_header(req.headers(), total);
                    if req.method() == Method::HEAD {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"steal-v1\"")
                            .body(Body::empty())
                            .unwrap();
                    }
                    if let Some((start, end)) = range {
                        st.range_requests.fetch_add(1, Ordering::Relaxed);
                        let is_slow_upper = start >= 1_048_576 && end - start + 1 > 8192;
                        let slice = st.data[start..=end].to_vec();
                        let body = if is_slow_upper {
                            let chunks: Vec<Result<Bytes, std::io::Error>> = slice
                                .chunks(32 * 1024)
                                .map(|c| Ok(Bytes::copy_from_slice(c)))
                                .collect();
                            let slow_stream =
                                stream::unfold(chunks.into_iter(), |mut iter| async move {
                                    let item = iter.next()?;
                                    tokio::time::sleep(Duration::from_millis(8)).await;
                                    Some((item, iter))
                                });
                            Body::from_stream(slow_stream)
                        } else {
                            Body::from(slice)
                        };
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"steal-v1\"")
                            .body(body)
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap()
                    }
                },
            ),
        )
        .with_state(state);

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let policy = loopback_policy(AppConfig::default());
    let engine = DynamicSegmentEngine::new(policy, pool, relay);

    let mut item = DownloadItem {
        url: format!("http://{addr}/big.bin"),
        file_name: "big.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 2,
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("multi-segment download succeeds");

    assert_eq!(outcome.total_bytes, payload_len as u64);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert!(
        outcome.steals_performed >= 1,
        "expected at least 1 live CAS work-steal bisection, got {}",
        outcome.steals_performed
    );
    assert!(
        item.segments.len() >= 3,
        "expected >= 3 segments after CAS bisection, got {}",
        item.segments.len()
    );
    for seg in &item.segments {
        assert_eq!(
            seg.start_byte % 4096,
            0,
            "segment start {} must be 4 KiB page-aligned",
            seg.start_byte
        );
    }

    let disk_bytes = std::fs::read(&outcome.target_path).unwrap();
    assert_eq!(disk_bytes, *payload);
    assert!(!tmp.path().join("big.bin.mhs.part").exists());
}

#[tokio::test]
async fn http_200_no_range_graceful_single_stream_fallback_cancels_siblings() {
    let payload_len = 512 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new(
        (0..payload_len)
            .map(|i| ((i * 73 + 9) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&payload);

    #[derive(Clone)]
    struct NoRangeState {
        data: Arc<Vec<u8>>,
        get_count: Arc<AtomicUsize>,
        cancelled_streams: Arc<AtomicUsize>,
    }

    struct DropCounter(Arc<AtomicUsize>, bool);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            if !self.1 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let state = NoRangeState {
        data: payload.clone(),
        get_count: Arc::new(AtomicUsize::new(0)),
        cancelled_streams: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            "/norange.bin",
            any(
                |State(st): State<NoRangeState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    if range_hdr.as_deref() == Some("bytes=0-0") {
                        // Initial probe sees Accept-Ranges / 206 so engine tries multi-segment,
                        // then subsequent range requests ignore Range and return HTTP 200 OK.
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(vec![st.data[0]]))
                            .unwrap();
                    }

                    st.get_count.fetch_add(1, Ordering::Relaxed);
                    let data = st.data.clone();
                    let cancelled = st.cancelled_streams.clone();
                    let body_stream = stream::unfold(
                        (0usize, DropCounter(cancelled, false)),
                        move |(offset, mut guard)| {
                            let data = data.clone();
                            async move {
                                if offset >= data.len() {
                                    guard.1 = true;
                                    let _ = guard.1;
                                    return None;
                                }
                                let end = (offset + 64 * 1024).min(data.len());
                                let chunk = Bytes::copy_from_slice(&data[offset..end]);
                                if offset > 0 {
                                    tokio::time::sleep(Duration::from_millis(2)).await;
                                }
                                Some((Ok::<Bytes, std::io::Error>(chunk), (end, guard)))
                            }
                        },
                    );
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(http::header::CONTENT_LENGTH, total)
                        .body(Body::from_stream(body_stream))
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    let mut item = DownloadItem {
        url: format!("http://{addr}/norange.bin"),
        file_name: "norange.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 4,
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("HTTP 200 single-stream fallback succeeds");

    assert!(outcome.fell_back_to_single_stream);
    assert!(!item.resume_supported);
    assert_eq!(outcome.total_bytes, payload_len as u64);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert_eq!(std::fs::read(&outcome.target_path).unwrap(), *payload);
    assert!(
        state.cancelled_streams.load(Ordering::Relaxed) >= 1,
        "expected sibling 200 OK streams to be cancelled cleanly"
    );
}

#[tokio::test]
async fn golden_suite_c_v124_mhs_part_resume_matches_expected_byte_for_byte() {
    let raw_db = std::fs::read(fixture_path("downloads/mehedi_downloads_full_v124.json")).unwrap();
    let db: DownloadDatabase = serde_json::from_slice(&raw_db).unwrap();
    let mut item = db.items[0].clone();
    item.normalize_after_load();
    assert_eq!(item.segments.len(), 4);

    let expected_bytes =
        Arc::new(std::fs::read(fixture_path("downloads/sample.bin.expected")).unwrap());
    let expected_sha = sha256_hex(&expected_bytes);

    let tmp = tempfile::tempdir().unwrap();
    let part_dest = tmp.path().join("sample.bin.mhs.part");
    std::fs::copy(fixture_path("downloads/sample.bin.mhs.part"), &part_dest).unwrap();

    #[derive(Clone)]
    struct ResumeState {
        data: Arc<Vec<u8>>,
        observed_ranges: Arc<Mutex<Vec<String>>>,
    }

    let state = ResumeState {
        data: expected_bytes.clone(),
        observed_ranges: Arc::new(Mutex::new(Vec::new())),
    };

    let router = Router::new()
        .route(
            "/releases/sample.bin",
            any(
                |State(st): State<ResumeState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    if let Some(r) = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                    {
                        st.observed_ranges.lock().unwrap().push(r.to_string());
                    }
                    if let Some((start, end)) = parse_range_header(req.headers(), total) {
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"abc123strong\"")
                            .body(Body::from(st.data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"abc123strong\"")
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap()
                    }
                },
            ),
        )
        .with_state(state.clone());

    let addr = start_axum_server(router).await;
    item.url = format!("http://{addr}/releases/sample.bin");
    item.save_directory = tmp.path().to_string_lossy().into_owned();
    item.part_file_path = part_dest.to_string_lossy().into_owned();

    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("Golden Suite C .mhs.part resume succeeds");

    assert_eq!(outcome.sha256_hex, expected_sha);
    assert_eq!(outcome.total_bytes, expected_bytes.len() as u64);
    assert!(!outcome.restarted_from_overlap_mismatch);

    // Confirm 64-byte overlap Range requests were issued for the 4 partially-filled segments
    let ranges = state.observed_ranges.lock().unwrap().clone();
    assert!(
        ranges.iter().any(|r| r == "bytes=32704-65535"),
        "expected 64-byte overlap range bytes=32704-65535, got {ranges:?}"
    );
    assert!(
        ranges.iter().any(|r| r == "bytes=98240-131071"),
        "expected 64-byte overlap range bytes=98240-131071, got {ranges:?}"
    );
    assert!(
        ranges.iter().any(|r| r == "bytes=163776-196607"),
        "expected 64-byte overlap range bytes=163776-196607, got {ranges:?}"
    );
    assert!(
        ranges.iter().any(|r| r == "bytes=229312-262143"),
        "expected 64-byte overlap range bytes=229312-262143, got {ranges:?}"
    );

    let final_bytes = std::fs::read(&outcome.target_path).unwrap();
    assert_eq!(final_bytes, *expected_bytes);
    let mut f = std::fs::File::open(&outcome.target_path).unwrap();
    assert_eq!(
        compute_reader_checksum(&mut f, ChecksumAlgo::Sha256).unwrap(),
        expected_sha
    );
    assert!(
        !part_dest.exists(),
        ".mhs.part should be moved to final target"
    );
}

#[tokio::test]
async fn overlap_mismatch_wipes_part_file_and_restarts_cleanly_from_byte_zero() {
    let total_len = 262_144usize;
    let new_payload: Arc<Vec<u8>> = Arc::new(
        (0..total_len)
            .map(|i| ((i.wrapping_mul(17) ^ 0x5A) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&new_payload);

    let tmp = tempfile::tempdir().unwrap();
    let part_dest = tmp.path().join("mutated.bin.mhs.part");
    // Pre-populate stale .mhs.part with 0xAA bytes so 64-byte overlap MUST mismatch server bytes
    let mut stale_part = vec![0u8; total_len];
    for s in 0..4usize {
        let start = s * 65_536;
        stale_part[start..start + 32_768].fill(0xAA);
    }
    std::fs::write(&part_dest, &stale_part).unwrap();

    let server_data = new_payload.clone();
    let router = Router::new().route(
        "/mutated.bin",
        any(move |req: Request<Body>| {
            let data = server_data.clone();
            async move {
                let total = data.len();
                // Weak ETag + same Content-Length so header validator does NOT trigger early,
                // forcing 64-byte wire overlap verification to catch the mutation.
                if let Some((start, end)) = parse_range_header(req.headers(), total) {
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        )
                        .header(http::header::CONTENT_LENGTH, end - start + 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .header(http::header::ETAG, "W/\"weak-etag\"")
                        .body(Body::from(data[start..=end].to_vec()))
                        .unwrap()
                } else {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(http::header::CONTENT_LENGTH, total)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(data.as_ref().clone()))
                        .unwrap()
                }
            }
        }),
    );

    let addr = start_axum_server(router).await;
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    let mut item = DownloadItem {
        url: format!("http://{addr}/mutated.bin"),
        file_name: "mutated.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        part_file_path: part_dest.to_string_lossy().into_owned(),
        total_bytes: total_len as i64,
        downloaded_bytes: 131_072,
        resume_supported: true,
        segments: (0..4)
            .map(|i| SegmentChunk {
                segment_index: i,
                start_byte: (i as i64) * 65_536,
                end_byte: ((i as i64) + 1) * 65_536 - 1,
                downloaded_bytes: 32_768,
                segment_state: "Paused".into(),
                part_file_path: String::new(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("overlap mismatch cleanly restarts and completes");

    assert!(outcome.restarted_from_overlap_mismatch);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert_eq!(std::fs::read(&outcome.target_path).unwrap(), *new_payload);
    assert!(!part_dest.exists());
}

#[tokio::test]
async fn browser_relay_hub_notify_wakeup_chunk_write_and_410_gone_cancellation() {
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let hub = Arc::new(BrowserRelayHub::new(pool.clone()));

    let out_path = tmp.path().join("relayed.bin");
    let out_file = pool
        .open_or_create(out_path.clone(), None, true)
        .await
        .unwrap();

    // 1. Measure Notify wakeup latency (< 5 ms target, should be < 1.5 ms)
    let wait_cancel = CancellationToken::new();
    let hub_waiter = hub.clone();
    let wait_tok = wait_cancel.clone();
    let ready_flag = Arc::new(AtomicBool::new(false));
    let ready_flag_w = ready_flag.clone();
    let waiter_handle = tokio::spawn(async move {
        ready_flag_w.store(true, Ordering::Release);
        hub_waiter
            .wait_for_jobs(Duration::from_secs(20), &wait_tok)
            .await
    });

    while !ready_flag.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(5)).await;

    let job_cancel = CancellationToken::new();
    let t_enqueue = Instant::now();
    let job_handle = hub.enqueue_job(
        RelayJobRequest {
            url: "https://video.example/protected.mp4".into(),
            source_tab_id: 42,
            referer: "https://video.example/watch".into(),
            origin: "https://video.example".into(),
            omit_cookies: false,
            expected_total_bytes: 16_384,
        },
        out_file.clone(),
        job_cancel.clone(),
        None,
    );

    let claimed = waiter_handle.await.unwrap();
    let wakeup_elapsed = t_enqueue.elapsed();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].job_id, job_handle.job_id());
    assert_eq!(claimed[0].tab_id, 42);
    assert!(
        wakeup_elapsed < Duration::from_millis(5),
        "Notify wakeup took {:?} (>= 5 ms)",
        wakeup_elapsed
    );

    // 2. Push valid chunks & enforce bounds
    let chunk1 = Bytes::from(vec![0x11u8; 8192]);
    let chunk2 = Bytes::from(vec![0x22u8; 8192]);
    assert_eq!(
        hub.push_chunk(job_handle.job_id(), 0, 16_384, chunk1).await,
        RelayChunkStatus::Ok
    );
    assert_eq!(
        hub.push_chunk(job_handle.job_id(), 8192, 16_384, chunk2)
            .await,
        RelayChunkStatus::Ok
    );

    // Oversized chunk (> 32 MiB) -> BadRequest (400)
    let too_big = Bytes::from(vec![0u8; MAX_RELAY_CHUNK_BYTES + 1]);
    assert_eq!(
        hub.push_chunk(job_handle.job_id(), 0, 16_384, too_big)
            .await,
        RelayChunkStatus::BadRequest
    );

    // Seek gap > 32 MiB -> BadRequest (400)
    assert_eq!(
        hub.push_chunk(
            job_handle.job_id(),
            (16_384 + MAX_RELAY_SEEK_GAP_BYTES + 1) as i64,
            -1,
            Bytes::from_static(b"x"),
        )
        .await,
        RelayChunkStatus::BadRequest
    );

    // Cancel job -> subsequent push_chunk returns 410 Gone (Cancelled)
    assert!(hub.cancel_job(job_handle.job_id()));
    assert_eq!(
        hub.push_chunk(
            job_handle.job_id(),
            16_384,
            16_384,
            Bytes::from_static(b"late")
        )
        .await,
        RelayChunkStatus::Cancelled
    );

    pool.flush_all(out_file.clone()).await.unwrap();
    drop(out_file);
    let written = std::fs::read(&out_path).unwrap();
    assert_eq!(written.len(), 16_384);
    assert!(written[..8192].iter().all(|&b| b == 0x11));
    assert!(written[8192..].iter().all(|&b| b == 0x22));

    // 3. Test 403 -> BrowserRelayHub automatic fallback in DynamicSegmentEngine
    let router = Router::new().route("/auth-only.bin", any(|| async { StatusCode::FORBIDDEN }));
    let addr = start_axum_server(router).await;
    let engine = DynamicSegmentEngine::new(
        loopback_policy(AppConfig::default()),
        pool.clone(),
        hub.clone(),
    );

    let relay_payload = vec![0x7Eu8; 32_768];
    let relay_payload_copy = relay_payload.clone();
    let hub_feeder = hub.clone();
    let feed_tok = CancellationToken::new();
    let feed_tok_inner = feed_tok.clone();
    let feeder = tokio::spawn(async move {
        let jobs = hub_feeder
            .wait_for_jobs(Duration::from_secs(5), &feed_tok_inner)
            .await;
        assert_eq!(jobs.len(), 1);
        let jid = &jobs[0].job_id;
        assert_eq!(
            hub_feeder
                .push_chunk(
                    jid,
                    0,
                    relay_payload_copy.len() as i64,
                    Bytes::from(relay_payload_copy)
                )
                .await,
            RelayChunkStatus::Ok
        );
        assert!(hub_feeder.complete_job(jid, true, None));
    });

    let mut relay_item = DownloadItem {
        url: format!("http://{addr}/auth-only.bin"),
        file_name: "auth_only.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        source_tab_id: 9,
        ..Default::default()
    };

    let relay_outcome = engine
        .download_item(&mut relay_item, CancellationToken::new(), None)
        .await
        .expect("403 with source_tab_id >= 0 falls back to BrowserRelayHub");
    feeder.await.unwrap();

    assert!(relay_outcome.used_browser_relay);
    assert_eq!(relay_outcome.total_bytes, relay_payload.len() as u64);
    assert_eq!(relay_outcome.sha256_hex, sha256_hex(&relay_payload));
    assert_eq!(
        std::fs::read(&relay_outcome.target_path).unwrap(),
        relay_payload
    );

    // GoogleVideo sanitizer & adaptive 429 check
    let (clean_gv, clen) = sanitize_googlevideo_url(
        "https://rr1---sn-test.googlevideo.com/videoplayback?itag=137&clen=8388608&mime=video%2Fmp4&alr=yes&rn=4&rbuf=0&ump=1&sabr=1&range=0-1024&sparams=clen,mime",
    );
    assert_eq!(clen, Some(8_388_608));
    assert!(!clean_gv.contains("alr="));
    assert!(!clean_gv.contains("rn="));
    assert!(!clean_gv.contains("rbuf="));
    assert!(!clean_gv.contains("ump="));
    assert!(!clean_gv.contains("sabr="));
    assert!(!clean_gv.contains("range="));
    assert_eq!(googlevideo_burst_slice_bytes(&clean_gv), Some(4_194_304));
    assert_eq!(
        googlevideo_burst_slice_bytes(
            "https://rr1---sn-test.googlevideo.com/videoplayback?mime=audio%2Fmp4&clen=100"
        ),
        Some(1_048_576)
    );

    let throttle_item = DownloadItem {
        max_connections: 8,
        ..Default::default()
    };
    engine.record_host_throttle("cdn.slow.example", Some("1"), 8);
    assert_eq!(
        engine.effective_host_cap("cdn.slow.example", &throttle_item, None),
        4
    );
    engine.record_host_throttle("cdn.slow.example", Some("1"), 4);
    assert_eq!(
        engine.effective_host_cap("cdn.slow.example", &throttle_item, None),
        2
    );
    engine.record_host_throttle("cdn.slow.example", Some("1"), 2);
    assert_eq!(
        engine.effective_host_cap("cdn.slow.example", &throttle_item, None),
        1
    );
    engine.record_host_throttle("cdn.slow.example", Some("1"), 1);
    assert_eq!(
        engine.effective_host_cap("cdn.slow.example", &throttle_item, None),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn bench_32seg_loopback() {
    let total_len = 64 * 1024 * 1024usize; // 64 MiB
    let payload: Arc<Bytes> = Arc::new(Bytes::from(vec![0x5Cu8; total_len]));

    let server_data = payload.clone();
    let router = Router::new().route(
        "/bench.bin",
        any(move |req: Request<Body>| {
            let data = server_data.clone();
            async move {
                let total = data.len();
                if let Some((start, end)) = parse_range_header(req.headers(), total) {
                    let slice = data.slice(start..=end);
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        )
                        .header(http::header::CONTENT_LENGTH, end - start + 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(slice))
                        .unwrap()
                } else {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(http::header::CONTENT_LENGTH, total)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(data.as_ref().clone()))
                        .unwrap()
                }
            }
        }),
    );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    let mut item = DownloadItem {
        url: format!("http://{addr}/bench.bin"),
        file_name: "bench.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 32,
        ..Default::default()
    };

    let t0 = Instant::now();
    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("32-segment loopback bench succeeds");
    let elapsed = t0.elapsed();
    let gbps = (total_len as f64) / elapsed.as_secs_f64() / 1_000_000_000.0;
    let gibps = (total_len as f64) / elapsed.as_secs_f64() / (1024.0 * 1024.0 * 1024.0);
    println!(
        "bench_32seg_loopback: {} MiB in {:?} ({:.2} GB/s | {:.2} GiB/s)",
        total_len / (1024 * 1024),
        elapsed,
        gbps,
        gibps
    );
    assert_eq!(outcome.total_bytes, total_len as u64);
}

#[test]
fn concurrent_try_steal_half_maintains_exact_disjoint_coverage() {
    let total = 32 * 1024 * 1024u64;
    let table = Arc::new(SegmentTable::new(Some(total), 4, 128, true));

    // Simulate concurrent worker claim advances mixed with multi-threaded CAS stealing.
    let worker_handles: Vec<_> = (0..4)
        .map(|slot_idx| {
            let tbl = table.clone();
            std::thread::spawn(move || {
                let slot = tbl.slot(slot_idx).unwrap();
                let start = slot.start.load(Ordering::Relaxed);
                for _ in 0..16 {
                    let cur = slot.downloaded.load(Ordering::Acquire);
                    let add = 131_072u64;
                    slot.claimed
                        .store(cur.saturating_add(add), Ordering::SeqCst);
                    let end = slot.end.load(Ordering::SeqCst);
                    let allowed = end
                        .saturating_sub(start)
                        .saturating_add(1)
                        .saturating_sub(cur);
                    if allowed == 0 {
                        slot.claimed.store(cur, Ordering::Release);
                        break;
                    }
                    let take = add.min(allowed);
                    slot.claimed
                        .store(cur.saturating_add(take), Ordering::Release);
                    slot.downloaded.fetch_add(take, Ordering::Release);
                }
            })
        })
        .collect();

    let stealer_handles: Vec<_> = (0..8)
        .map(|_| {
            let tbl = table.clone();
            std::thread::spawn(move || {
                for _ in 0..8 {
                    let _ = tbl.try_steal_half(128);
                    std::thread::yield_now();
                }
            })
        })
        .collect();

    for h in worker_handles {
        h.join().unwrap();
    }
    for h in stealer_handles {
        h.join().unwrap();
    }

    let persisted = table.to_persisted_segments("ignored.part");
    assert!(
        persisted.len() > 4,
        "expected concurrent stealing to expand segments, got {}",
        persisted.len()
    );
    let mut cursor = 0i64;
    for seg in &persisted {
        assert_eq!(seg.start_byte, cursor, "gap or overlap at segment {seg:?}");
        assert!(seg.end_byte >= seg.start_byte);
        assert!(
            seg.downloaded_bytes <= seg.end_byte - seg.start_byte + 1,
            "worker over-wrote beyond stolen boundary in {seg:?}"
        );
        cursor = seg.end_byte + 1;
    }
    assert_eq!(cursor as u64, total);
}

#[tokio::test]
async fn ttfb_preemption_and_http_429_cooldown_recover_cleanly() {
    let payload_len = 512 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new((0..payload_len).map(|i| (i & 0xFF) as u8).collect());
    let expected_sha = sha256_hex(&payload);

    #[derive(Clone)]
    struct FaultState {
        data: Arc<Vec<u8>>,
        ttfb_hits: Arc<AtomicUsize>,
        rl_hits: Arc<AtomicUsize>,
    }

    let state = FaultState {
        data: payload.clone(),
        ttfb_hits: Arc::new(AtomicUsize::new(0)),
        rl_hits: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            "/stalled-ttfb.bin",
            any(
                |State(st): State<FaultState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if range_hdr == "bytes=0-0" {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(vec![st.data[0]]))
                            .unwrap();
                    }

                    let hit = st.ttfb_hits.fetch_add(1, Ordering::Relaxed);
                    if hit == 0 {
                        // Stall headers longer than test TTFB preemption timeout (80 ms).
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    if let Some((start, end)) = parse_range_header(req.headers(), total) {
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(st.data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap()
                    }
                },
            ),
        )
        .route(
            "/rate-limited.bin",
            any(
                |State(st): State<FaultState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if range_hdr == "bytes=0-0" {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(vec![st.data[0]]))
                            .unwrap();
                    }
                    let hit = st.rl_hits.fetch_add(1, Ordering::Relaxed);
                    if hit == 0 {
                        return Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header(http::header::RETRY_AFTER, "1")
                            .body(Body::empty())
                            .unwrap();
                    }
                    if let Some((start, end)) = parse_range_header(req.headers(), total) {
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(st.data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap()
                    }
                },
            ),
        )
        .with_state(state.clone());

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay)
        .with_timeouts(Duration::from_millis(80), Duration::from_secs(10));

    let mut ttfb_item = DownloadItem {
        url: format!("http://{addr}/stalled-ttfb.bin"),
        file_name: "stalled-ttfb.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };

    let ttfb_outcome = engine
        .download_item(&mut ttfb_item, CancellationToken::new(), None)
        .await
        .expect("TTFB-preempted worker respawns and succeeds");
    assert_eq!(ttfb_outcome.sha256_hex, expected_sha);
    assert!(
        state.ttfb_hits.load(Ordering::Relaxed) >= 2,
        "expected initial stalled GET to be preempted and retried"
    );

    // 429 cooldown + concurrency halving
    let mut rl_item = DownloadItem {
        url: format!("http://{addr}/rate-limited.bin"),
        file_name: "rate-limited.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 4,
        ..Default::default()
    };
    let rl_outcome = engine
        .download_item(&mut rl_item, CancellationToken::new(), None)
        .await
        .expect("429 Retry-After cooldown recovers cleanly");
    assert_eq!(rl_outcome.sha256_hex, expected_sha);
    assert_eq!(engine.effective_host_cap("127.0.0.1", &rl_item, None), 2);
}

#[tokio::test]
async fn slow_connection_shedding_cancels_slow_worker_and_completes() {
    let payload_len = 2 * 1024 * 1024usize;
    let payload: Arc<Vec<u8>> =
        Arc::new((0..payload_len).map(|i| ((i * 31) & 0xFF) as u8).collect());
    let expected_sha = sha256_hex(&payload);

    #[derive(Clone)]
    struct ShedState {
        data: Arc<Vec<u8>>,
        slow_attempts: Arc<AtomicUsize>,
    }

    let state = ShedState {
        data: payload.clone(),
        slow_attempts: Arc::new(AtomicUsize::new(0)),
    };

    let router = Router::new()
        .route(
            "/shed.bin",
            any(
                |State(st): State<ShedState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let Some((start, end)) = parse_range_header(req.headers(), total) else {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap();
                    };
                    if start == 0 && end == 0 {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(vec![st.data[0]]))
                            .unwrap();
                    }

                    let slice = st.data[start..=end].to_vec();
                    let body = if start >= 1_048_576
                        && st.slow_attempts.fetch_add(1, Ordering::Relaxed) == 0
                    {
                        // First attempt on upper segment starts slowly (< 25% of peak) then stalls to force slow-shedding.
                        let head = Bytes::copy_from_slice(&slice[..32_768]);
                        let tail = Bytes::copy_from_slice(&slice[32_768..]);
                        let s = stream::unfold(0u8, move |phase| {
                            let head = head.clone();
                            let tail = tail.clone();
                            async move {
                                match phase {
                                    0 => Some((Ok::<Bytes, std::io::Error>(head), 1)),
                                    1 => {
                                        tokio::time::sleep(Duration::from_millis(280)).await;
                                        Some((Ok(Bytes::copy_from_slice(&tail[..4096])), 2))
                                    }
                                    2 => {
                                        tokio::time::sleep(Duration::from_millis(600)).await;
                                        Some((Ok(tail.slice(4096..)), 3))
                                    }
                                    _ => None,
                                }
                            }
                        });
                        Body::from_stream(s)
                    } else if start < 1_048_576 {
                        // Fast worker completes first burst rapidly, ticking EWMA rate well above 65_536 B/s.
                        let mid = (slice.len() / 2).max(1);
                        let a = Bytes::copy_from_slice(&slice[..mid]);
                        let b = Bytes::copy_from_slice(&slice[mid..]);
                        let s = stream::unfold(0u8, move |phase| {
                            let a = a.clone();
                            let b = b.clone();
                            async move {
                                match phase {
                                    0 => Some((Ok::<Bytes, std::io::Error>(a), 1)),
                                    1 => {
                                        tokio::time::sleep(Duration::from_millis(270)).await;
                                        Some((Ok(b), 2))
                                    }
                                    2 => {
                                        tokio::time::sleep(Duration::from_millis(250)).await;
                                        Some((Ok(Bytes::new()), 3))
                                    }
                                    _ => None,
                                }
                            }
                        });
                        Body::from_stream(s)
                    } else {
                        Body::from(slice)
                    };

                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        )
                        .header(http::header::CONTENT_LENGTH, end - start + 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(body)
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let cfg = AppConfig {
        shed_slow_connections: true,
        ..Default::default()
    };
    let engine = DynamicSegmentEngine::new(loopback_policy(cfg), pool, relay)
        .with_timeouts(Duration::from_secs(10), Duration::from_millis(120));

    let mut item = DownloadItem {
        url: format!("http://{addr}/shed.bin"),
        file_name: "shed.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 2,
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("slow-shed respawned download succeeds");
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert!(
        state.slow_attempts.load(Ordering::Relaxed) >= 2,
        "expected slow connection to be shed and respawned"
    );
}

#[tokio::test]
async fn overlap_transient_stream_error_retries_without_wiping_part_file() {
    let total_len = 262_144usize;
    let partial_len = 131_072usize;
    let payload: Arc<Vec<u8>> = Arc::new(
        (0..total_len)
            .map(|i| ((i.wrapping_mul(43) ^ 0xA7) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&payload);

    let tmp = tempfile::tempdir().unwrap();
    let part_dest = tmp.path().join("transient_overlap.bin.mhs.part");
    std::fs::write(&part_dest, &payload[..partial_len]).unwrap();

    #[derive(Clone)]
    struct OverlapErrState {
        data: Arc<Vec<u8>>,
        resume_hits: Arc<AtomicUsize>,
        observed_ranges: Arc<Mutex<Vec<String>>>,
    }

    let state = OverlapErrState {
        data: payload.clone(),
        resume_hits: Arc::new(AtomicUsize::new(0)),
        observed_ranges: Arc::new(Mutex::new(Vec::new())),
    };

    let router = Router::new()
        .route(
            "/transient-overlap.bin",
            any(
                |State(st): State<OverlapErrState>, req: Request<Body>| async move {
                    let total = st.data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    if let Some(ref r) = range_hdr {
                        st.observed_ranges.lock().unwrap().push(r.clone());
                    }
                    if range_hdr.as_deref() == Some("bytes=0-0") {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"transient-v1\"")
                            .body(Body::from(vec![st.data[0]]))
                            .unwrap();
                    }

                    let Some((start, end)) = parse_range_header(req.headers(), total) else {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(st.data.as_ref().clone()))
                            .unwrap();
                    };

                    let attempt = st.resume_hits.fetch_add(1, Ordering::Relaxed);
                    if attempt == 0 {
                        // Send only 16 bytes of the 64-byte overlap prefix, then raise a transport error.
                        let first_16 = Bytes::copy_from_slice(&st.data[start..start + 16]);
                        let s = stream::unfold(Some(first_16), |mut first| async move {
                            if let Some(chunk) = first.take() {
                                Some((Ok::<Bytes, std::io::Error>(chunk), None))
                            } else {
                                Some((
                                    Err(std::io::Error::new(
                                        std::io::ErrorKind::ConnectionReset,
                                        "simulated mid-overlap drop",
                                    )),
                                    None,
                                ))
                            }
                        });
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::ETAG, "\"transient-v1\"")
                            .body(Body::from_stream(s))
                            .unwrap();
                    }

                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        )
                        .header(http::header::CONTENT_LENGTH, end - start + 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .header(http::header::ETAG, "\"transient-v1\"")
                        .body(Body::from(st.data[start..=end].to_vec()))
                        .unwrap()
                },
            ),
        )
        .with_state(state.clone());

    let addr = start_axum_server(router).await;
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    let mut item = DownloadItem {
        url: format!("http://{addr}/transient-overlap.bin"),
        file_name: "transient_overlap.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        part_file_path: part_dest.to_string_lossy().into_owned(),
        total_bytes: total_len as i64,
        downloaded_bytes: partial_len as i64,
        etag: "\"transient-v1\"".into(),
        max_connections: 1,
        resume_supported: true,
        segments: vec![SegmentChunk {
            segment_index: 0,
            start_byte: 0,
            end_byte: (total_len - 1) as i64,
            downloaded_bytes: partial_len as i64,
            segment_state: "Paused".into(),
            part_file_path: String::new(),
            ..Default::default()
        }],
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("transient error during overlap check should retry cleanly without wiping part");

    assert!(!outcome.restarted_from_overlap_mismatch);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert_eq!(std::fs::read(&outcome.target_path).unwrap(), *payload);
    assert_eq!(state.resume_hits.load(Ordering::Relaxed), 2);
    let ranges = state.observed_ranges.lock().unwrap().clone();
    assert!(
        ranges
            .iter()
            .filter(|r| r.as_str() == "bytes=131008-262143")
            .count()
            == 2,
        "expected fresh retry of 64-byte overlap Range bytes=131008-262143, got {ranges:?}"
    );
}

#[tokio::test]
async fn http_206_content_range_offset_and_total_mismatches_fail_closed() {
    let total_len = 262_144usize;
    let payload: Arc<Vec<u8>> = Arc::new(vec![0x3Cu8; total_len]);
    let data = payload.clone();

    let router = Router::new()
        .route(
            "/bad-offset.bin",
            any({
                let data = data.clone();
                move |req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let total = data.len();
                        let range_hdr = req
                            .headers()
                            .get(http::header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if range_hdr == "bytes=0-0" {
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                                .header(http::header::CONTENT_LENGTH, 1)
                                .header(http::header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(vec![data[0]]))
                                .unwrap();
                        }
                        // Return wrong start offset (512 instead of 0 / segment start)
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes 512-1023/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, 512)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(data[512..1024].to_vec()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/missing-cr.bin",
            any({
                let data = data.clone();
                move |req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let total = data.len();
                        let range_hdr = req
                            .headers()
                            .get(http::header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if range_hdr == "bytes=0-0" {
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                                .header(http::header::CONTENT_LENGTH, 1)
                                .header(http::header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(vec![data[0]]))
                                .unwrap();
                        }
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/bad-total.bin",
            any(move |req: Request<Body>| {
                let data = data.clone();
                async move {
                    let total = data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if range_hdr == "bytes=0-0" {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .body(Body::from(vec![data[0]]))
                            .unwrap();
                    }
                    let (start, end) = parse_range_header(req.headers(), total).unwrap();
                    let wrong_total = total * 2;
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{wrong_total}"),
                        )
                        .header(http::header::CONTENT_LENGTH, end - start + 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(data[start..=end].to_vec()))
                        .unwrap()
                }
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    for (path, fname) in [
        ("/bad-offset.bin", "bad_offset.bin"),
        ("/missing-cr.bin", "missing_cr.bin"),
        ("/bad-total.bin", "bad_total.bin"),
    ] {
        let mut item = DownloadItem {
            url: format!("http://{addr}{path}"),
            file_name: fname.into(),
            save_directory: tmp.path().to_string_lossy().into_owned(),
            max_connections: 2,
            ..Default::default()
        };
        let err = engine
            .download_item(&mut item, CancellationToken::new(), None)
            .await
            .expect_err("invalid HTTP 206 Content-Range must fail closed");
        assert!(
            matches!(err, mhs_core::error::MhsError::Io(_)),
            "expected InvalidData Io error for {path}, got {err:?}"
        );
        assert!(
            !tmp.path().join(fname).exists(),
            "corrupted target file must not be published for {path}"
        );
    }
}

#[test]
fn persisted_segments_validation_falls_back_cleanly_on_corrupt_layouts() {
    let mk = |idx: i32, start: i64, end: i64, dl: i64| SegmentChunk {
        segment_index: idx,
        start_byte: start,
        end_byte: end,
        downloaded_bytes: dl,
        segment_state: "Paused".into(),
        part_file_path: String::new(),
        ..Default::default()
    };

    // 1. total_bytes == Some(0) with non-empty segments falls back to completed zero-byte table.
    let z = SegmentTable::from_persisted_segments(&[mk(0, 0, 99, 10)], 100, Some(0), 4, 64, true);
    assert_eq!(z.total_downloaded(), 0);
    assert!(z.all_completed());

    // 2. Overlapping segments [0..99, 50..199] fall back cleanly.
    let overlap = SegmentTable::from_persisted_segments(
        &[mk(0, 0, 99, 50), mk(1, 50, 199, 50)],
        200,
        Some(200),
        4,
        64,
        true,
    );
    assert_eq!(overlap.total_downloaded(), 0);
    assert_eq!(overlap.allocated_len(), 1);
    let slot0 = overlap.slot(0).unwrap();
    assert_eq!(slot0.start.load(Ordering::Relaxed), 0);
    assert_eq!(slot0.end.load(Ordering::Acquire), 199);

    // 3. Gapped segments [0..99, 101..199] fall back cleanly.
    let gap = SegmentTable::from_persisted_segments(
        &[mk(0, 0, 99, 100), mk(1, 101, 199, 10)],
        200,
        Some(200),
        4,
        64,
        true,
    );
    assert_eq!(gap.total_downloaded(), 0);
    assert_eq!(gap.allocated_len(), 1);

    // 4. Short last segment / non-zero initial start fall back cleanly.
    let short = SegmentTable::from_persisted_segments(
        &[mk(0, 0, 99, 10), mk(1, 100, 149, 10)],
        200,
        Some(200),
        4,
        64,
        true,
    );
    assert_eq!(short.total_downloaded(), 0);
    let non_zero =
        SegmentTable::from_persisted_segments(&[mk(0, 10, 199, 10)], 200, Some(200), 4, 64, true);
    assert_eq!(non_zero.total_downloaded(), 0);

    // 5. Mixed open-ended segment or open-ended when total_bytes is known falls back cleanly.
    let mixed_open = SegmentTable::from_persisted_segments(
        &[mk(0, 0, 99, 10), mk(1, 100, -1, 0)],
        200,
        Some(200),
        4,
        64,
        true,
    );
    assert_eq!(mixed_open.total_downloaded(), 0);
    let known_open =
        SegmentTable::from_persisted_segments(&[mk(0, 0, -1, 10)], 200, Some(200), 4, 64, true);
    assert_eq!(known_open.total_downloaded(), 0);

    // 6. Valid unsorted contiguous layout is accepted and normalized in ascending order.
    let valid_unsorted = SegmentTable::from_persisted_segments(
        &[mk(1, 65_536, 131_071, 4096), mk(0, 0, 65_535, 8192)],
        131_072,
        Some(131_072),
        4,
        64,
        true,
    );
    assert_eq!(valid_unsorted.allocated_len(), 2);
    assert_eq!(valid_unsorted.total_downloaded(), 12_288);
    assert_eq!(
        valid_unsorted
            .slot(0)
            .unwrap()
            .start
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        valid_unsorted
            .slot(1)
            .unwrap()
            .start
            .load(Ordering::Relaxed),
        65_536
    );
}

#[tokio::test]
async fn http_200_fallback_with_changed_length_and_204_rejection() {
    let larger_payload: Arc<Vec<u8>> =
        Arc::new((0..4096).map(|i| ((i * 11) & 0xFF) as u8).collect());
    let smaller_payload: Arc<Vec<u8>> =
        Arc::new((0..300).map(|i| ((i * 13) & 0xFF) as u8).collect());
    let chunked_payload: Arc<Vec<u8>> =
        Arc::new((0..777).map(|i| ((i * 17) & 0xFF) as u8).collect());

    let router = Router::new()
        .route(
            "/grow-200.bin",
            any({
                let data = larger_payload.clone();
                move |req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let range_hdr = req
                            .headers()
                            .get(http::header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if range_hdr == "bytes=0-0" {
                            // Probe falsely reports 1024 bytes with Accept-Ranges.
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(http::header::CONTENT_RANGE, "bytes 0-0/1024")
                                .header(http::header::CONTENT_LENGTH, 1)
                                .header(http::header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(vec![data[0]]))
                                .unwrap();
                        }
                        // Actual GET ignores Range and returns 200 OK with 4096 bytes.
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, data.len())
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/shrink-200.bin",
            any({
                let data = smaller_payload.clone();
                move |req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let range_hdr = req
                            .headers()
                            .get(http::header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if range_hdr == "bytes=0-0" {
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(http::header::CONTENT_RANGE, "bytes 0-0/1024")
                                .header(http::header::CONTENT_LENGTH, 1)
                                .header(http::header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(vec![data[0]]))
                                .unwrap();
                        }
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_LENGTH, data.len())
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/chunked-200.bin",
            any({
                let data = chunked_payload.clone();
                move |req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let range_hdr = req
                            .headers()
                            .get(http::header::RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if range_hdr == "bytes=0-0" {
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(http::header::CONTENT_RANGE, "bytes 0-0/1024")
                                .header(http::header::CONTENT_LENGTH, 1)
                                .header(http::header::ACCEPT_RANGES, "bytes")
                                .body(Body::from(vec![data[0]]))
                                .unwrap();
                        }
                        let s = stream::once(async move {
                            Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&data))
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Body::from_stream(s))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/no-content-probe.bin",
            any(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/no-content-get.bin",
            any(|req: Request<Body>| async move {
                let range_hdr = req
                    .headers()
                    .get(http::header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if range_hdr == "bytes=0-0" {
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(http::header::CONTENT_RANGE, "bytes 0-0/512")
                        .header(http::header::CONTENT_LENGTH, 1)
                        .header(http::header::ACCEPT_RANGES, "bytes")
                        .body(Body::from(vec![0u8]))
                        .unwrap();
                }
                Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .body(Body::empty())
                    .unwrap()
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay);

    // 1. Single-segment (`max_connections: 1`) HTTP 200 fallback where new body is larger (4096 != 1024).
    let mut grow_item = DownloadItem {
        url: format!("http://{addr}/grow-200.bin"),
        file_name: "grow_200.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };
    let grow_out = engine
        .download_item(&mut grow_item, CancellationToken::new(), None)
        .await
        .expect("grown HTTP 200 fallback completes cleanly");
    assert!(grow_out.fell_back_to_single_stream);
    assert!(!grow_item.resume_supported);
    assert_eq!(grow_out.total_bytes, larger_payload.len() as u64);
    assert_eq!(grow_out.sha256_hex, sha256_hex(&larger_payload));
    assert_eq!(
        std::fs::read(&grow_out.target_path).unwrap(),
        *larger_payload
    );

    // 2. HTTP 200 fallback where new body is smaller (300 != 1024).
    let mut shrink_item = DownloadItem {
        url: format!("http://{addr}/shrink-200.bin"),
        file_name: "shrink_200.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 2,
        ..Default::default()
    };
    let shrink_out = engine
        .download_item(&mut shrink_item, CancellationToken::new(), None)
        .await
        .expect("shrunk HTTP 200 fallback completes cleanly");
    assert!(shrink_out.fell_back_to_single_stream);
    assert!(!shrink_item.resume_supported);
    assert_eq!(shrink_out.total_bytes, smaller_payload.len() as u64);
    assert_eq!(
        std::fs::read(&shrink_out.target_path).unwrap(),
        *smaller_payload
    );

    // 3. HTTP 200 fallback where Content-Length is absent (chunked).
    let mut chunk_item = DownloadItem {
        url: format!("http://{addr}/chunked-200.bin"),
        file_name: "chunked_200.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };
    let chunk_out = engine
        .download_item(&mut chunk_item, CancellationToken::new(), None)
        .await
        .expect("chunked HTTP 200 fallback completes cleanly");
    assert!(chunk_out.fell_back_to_single_stream);
    assert_eq!(chunk_out.total_bytes, chunked_payload.len() as u64);
    assert_eq!(
        std::fs::read(&chunk_out.target_path).unwrap(),
        *chunked_payload
    );

    // 4. Reject HTTP 204 No Content on both probe and GET.
    for (ep, fname) in [
        ("/no-content-probe.bin", "nc_probe.bin"),
        ("/no-content-get.bin", "nc_get.bin"),
    ] {
        let mut nc_item = DownloadItem {
            url: format!("http://{addr}{ep}"),
            file_name: fname.into(),
            save_directory: tmp.path().to_string_lossy().into_owned(),
            max_connections: 1,
            ..Default::default()
        };
        let err = engine
            .download_item(&mut nc_item, CancellationToken::new(), None)
            .await
            .expect_err("HTTP 204 No Content must be rejected");
        assert!(
            matches!(
                err,
                mhs_core::error::MhsError::HttpStatus { status: 204, .. }
            ),
            "expected HttpStatus 204 for {ep}, got {err:?}"
        );
        assert!(!tmp.path().join(fname).exists());
    }
}

#[tokio::test]
async fn stale_larger_part_truncated_on_unknown_len_and_relay_clears_stale_metadata() {
    let payload: Arc<Vec<u8>> = Arc::new((0..500).map(|i| ((i * 29 + 3) & 0xFF) as u8).collect());
    let expected_sha = sha256_hex(&payload);

    let tmp = tempfile::tempdir().unwrap();
    let stale_part = tmp.path().join("fresh_unknown.bin.mhs.part");
    std::fs::write(&stale_part, vec![0xDEu8; 4096]).unwrap();

    let router = Router::new()
        .route(
            "/unknown-len.bin",
            any({
                let data = payload.clone();
                move |_req: Request<Body>| {
                    let data = data.clone();
                    async move {
                        let s = stream::once(async move {
                            Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(&data))
                        });
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Body::from_stream(s))
                            .unwrap()
                    }
                }
            }),
        )
        .route("/relay-403.bin", any(|| async { StatusCode::FORBIDDEN }));

    let addr = start_axum_server(router).await;
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine =
        DynamicSegmentEngine::new(loopback_policy(AppConfig::default()), pool, relay.clone());

    let mut fresh_item = DownloadItem {
        url: format!("http://{addr}/unknown-len.bin"),
        file_name: "fresh_unknown.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let out = engine
        .download_item(&mut fresh_item, CancellationToken::new(), None)
        .await
        .expect("fresh unknown-length download truncates pre-existing larger .mhs.part");
    assert_eq!(out.total_bytes, payload.len() as u64);
    assert_eq!(out.sha256_hex, expected_sha);
    assert_eq!(std::fs::read(&out.target_path).unwrap(), *payload);
    assert!(!stale_part.exists());

    // Pre-populate stale larger item.total_bytes AND stale item.segments before 403 -> BrowserRelayHub fallback.
    let relay_payload = vec![0x42u8; 2048];
    let relay_copy = relay_payload.clone();
    let hub = relay.clone();
    let feeder = tokio::spawn(async move {
        let jobs = hub
            .wait_for_jobs(Duration::from_secs(5), &CancellationToken::new())
            .await;
        assert_eq!(jobs.len(), 1);
        let jid = &jobs[0].job_id;
        assert_eq!(
            hub.push_chunk(jid, 0, relay_copy.len() as i64, Bytes::from(relay_copy))
                .await,
            RelayChunkStatus::Ok
        );
        assert!(hub.complete_job(jid, true, None));
    });

    let mut relay_item = DownloadItem {
        url: format!("http://{addr}/relay-403.bin"),
        file_name: "relay_stale.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        source_tab_id: 7,
        total_bytes: 128_000,
        segments: vec![
            SegmentChunk {
                segment_index: 0,
                start_byte: 0,
                end_byte: 63_999,
                downloaded_bytes: 0,
                segment_state: "Paused".into(),
                part_file_path: String::new(),
                ..Default::default()
            },
            SegmentChunk {
                segment_index: 1,
                start_byte: 64_000,
                end_byte: 127_999,
                downloaded_bytes: 0,
                segment_state: "Paused".into(),
                part_file_path: String::new(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let relay_out = engine
        .download_item(&mut relay_item, CancellationToken::new(), None)
        .await
        .expect("relay fallback finalizes at exact relayed_bytes");
    feeder.await.unwrap();

    assert!(relay_out.used_browser_relay);
    assert_eq!(relay_out.total_bytes, relay_payload.len() as u64);
    assert_eq!(relay_item.total_bytes, relay_payload.len() as i64);
    assert!(relay_item.segments.is_empty());
    assert_eq!(relay_out.sha256_hex, sha256_hex(&relay_payload));
    assert_eq!(
        std::fs::read(&relay_out.target_path).unwrap(),
        relay_payload
    );
}

#[test]
fn segment_table_uses_1_based_indices_and_normalizes_legacy_zero_based() {
    let table = SegmentTable::new(Some(2 * 1024 * 1024), 4, 64, true);
    assert_eq!(table.allocated_len(), 4);
    let initial = table.to_persisted_segments("video.mp4.mhs.part");
    let indices: Vec<i32> = initial.iter().map(|s| s.segment_index).collect();
    assert_eq!(indices, vec![1, 2, 3, 4]);

    let stolen_idx = table
        .try_steal_half(64)
        .expect("steal from 4-segment table");
    assert_eq!(stolen_idx, 4);
    assert_eq!(
        table
            .slot(stolen_idx)
            .unwrap()
            .segment_index
            .load(Ordering::Relaxed),
        5
    );
    let after_steal = table.to_persisted_segments("video.mp4.mhs.part");
    assert_eq!(after_steal.len(), 5);
    let mut stolen_indices: Vec<i32> = after_steal.iter().map(|s| s.segment_index).collect();
    stolen_indices.sort_unstable();
    assert_eq!(stolen_indices, vec![1, 2, 3, 4, 5]);

    let legacy_zero_based = vec![
        SegmentChunk {
            segment_index: 0,
            start_byte: 0,
            end_byte: 1_048_575,
            downloaded_bytes: 262_144,
            segment_state: "Paused".into(),
            ..Default::default()
        },
        SegmentChunk {
            segment_index: 1,
            start_byte: 1_048_576,
            end_byte: 2_097_151,
            downloaded_bytes: 0,
            segment_state: "Paused".into(),
            ..Default::default()
        },
    ];
    let resumed = SegmentTable::from_persisted_segments(
        &legacy_zero_based,
        2 * 1024 * 1024,
        Some(2 * 1024 * 1024),
        4,
        64,
        true,
    );
    let resumed_persisted = resumed.to_persisted_segments("video.mp4.mhs.part");
    let resumed_indices: Vec<i32> = resumed_persisted.iter().map(|s| s.segment_index).collect();
    assert_eq!(resumed_indices, vec![1, 2]);
}

fn fb_iso_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn fb_iso_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.push(((flags >> 16) & 0xFF) as u8);
    body.push(((flags >> 8) & 0xFF) as u8);
    body.push((flags & 0xFF) as u8);
    body.extend_from_slice(payload);
    fb_iso_box(fourcc, &body)
}

fn build_exact_len_progressive_mp4(is_video: bool, exact_total_bytes: usize) -> Vec<u8> {
    let build = |payload_len: usize| -> Vec<u8> {
        let ftyp = fb_iso_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");
        let mut tkhd_p = vec![0u8; 80];
        let track_id: u32 = if is_video { 1 } else { 2 };
        tkhd_p[8..12].copy_from_slice(&track_id.to_be_bytes());
        if is_video {
            tkhd_p[72..76].copy_from_slice(&(1280u32 << 16).to_be_bytes());
            tkhd_p[76..80].copy_from_slice(&(720u32 << 16).to_be_bytes());
        }
        let tkhd = fb_iso_full_box(b"tkhd", 0, 3, &tkhd_p);

        let mut mdhd_p = vec![0u8; 20];
        let timescale: u32 = if is_video { 90_000 } else { 48_000 };
        mdhd_p[8..12].copy_from_slice(&timescale.to_be_bytes());
        mdhd_p[12..16].copy_from_slice(&3000u32.to_be_bytes());
        mdhd_p[16..18].copy_from_slice(&0x55C4u16.to_be_bytes());
        let mdhd = fb_iso_full_box(b"mdhd", 0, 0, &mdhd_p);

        let mut hdlr_p = Vec::new();
        hdlr_p.extend_from_slice(&0u32.to_be_bytes());
        hdlr_p.extend_from_slice(if is_video { b"vide" } else { b"soun" });
        hdlr_p.extend_from_slice(&[0u8; 12]);
        hdlr_p.extend_from_slice(b"Handler\0");
        let hdlr = fb_iso_full_box(b"hdlr", 0, 0, &hdlr_p);

        let stsd = if is_video {
            let mut entry = Vec::new();
            entry.extend_from_slice(&[0u8; 6]);
            entry.extend_from_slice(&1u16.to_be_bytes());
            entry.extend_from_slice(&[0u8; 16]);
            entry.extend_from_slice(&1280u16.to_be_bytes());
            entry.extend_from_slice(&720u16.to_be_bytes());
            entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            entry.extend_from_slice(&0u32.to_be_bytes());
            entry.extend_from_slice(&1u16.to_be_bytes());
            entry.extend_from_slice(&[0u8; 32]);
            entry.extend_from_slice(&0x0018u16.to_be_bytes());
            entry.extend_from_slice(&(-1i16).to_be_bytes());
            let mut stsd_p = Vec::new();
            stsd_p.extend_from_slice(&1u32.to_be_bytes());
            stsd_p.extend_from_slice(&fb_iso_box(b"avc1", &entry));
            fb_iso_full_box(b"stsd", 0, 0, &stsd_p)
        } else {
            let asc = [0x11u8, 0x90];
            let mut esds = Vec::new();
            esds.push(0x03);
            esds.push((20 + asc.len()) as u8);
            esds.extend_from_slice(&1u16.to_be_bytes());
            esds.push(0x00);
            esds.push(0x04);
            esds.push((13 + 2 + asc.len()) as u8);
            esds.push(0x40);
            esds.push(0x15);
            esds.extend_from_slice(&[0x00, 0x06, 0x00]);
            esds.extend_from_slice(&128_000u32.to_be_bytes());
            esds.extend_from_slice(&128_000u32.to_be_bytes());
            esds.push(0x05);
            esds.push(asc.len() as u8);
            esds.extend_from_slice(&asc);
            let esds_box = fb_iso_full_box(b"esds", 0, 0, &esds);

            let mut entry = Vec::new();
            entry.extend_from_slice(&[0u8; 6]);
            entry.extend_from_slice(&1u16.to_be_bytes());
            entry.extend_from_slice(&[0u8; 8]);
            entry.extend_from_slice(&2u16.to_be_bytes());
            entry.extend_from_slice(&16u16.to_be_bytes());
            entry.extend_from_slice(&0u32.to_be_bytes());
            entry.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
            entry.extend_from_slice(&esds_box);
            let mut stsd_p = Vec::new();
            stsd_p.extend_from_slice(&1u32.to_be_bytes());
            stsd_p.extend_from_slice(&fb_iso_box(b"mp4a", &entry));
            fb_iso_full_box(b"stsd", 0, 0, &stsd_p)
        };

        let mut stts_p = Vec::new();
        stts_p.extend_from_slice(&1u32.to_be_bytes());
        stts_p.extend_from_slice(&1u32.to_be_bytes());
        stts_p.extend_from_slice(&3000u32.to_be_bytes());
        let stts = fb_iso_full_box(b"stts", 0, 0, &stts_p);

        let mut stsc_p = Vec::new();
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
        let stsc = fb_iso_full_box(b"stsc", 0, 0, &stsc_p);

        let mut stsz_p = Vec::new();
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&1u32.to_be_bytes());
        stsz_p.extend_from_slice(&(payload_len as u32).to_be_bytes());
        let stsz = fb_iso_full_box(b"stsz", 0, 0, &stsz_p);

        let build_moov = |mdat_data_start: u64| -> Vec<u8> {
            let mut stco_p = Vec::new();
            stco_p.extend_from_slice(&1u32.to_be_bytes());
            stco_p.extend_from_slice(&(mdat_data_start as u32).to_be_bytes());
            let stco = fb_iso_full_box(b"stco", 0, 0, &stco_p);
            let stbl = fb_iso_box(
                b"stbl",
                &[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco].concat(),
            );
            let minf = fb_iso_box(b"minf", &stbl);
            let mdia = fb_iso_box(b"mdia", &[mdhd.clone(), hdlr.clone(), minf].concat());
            let trak = fb_iso_box(b"trak", &[tkhd.clone(), mdia].concat());
            fb_iso_box(b"moov", &trak)
        };

        let moov_len = build_moov(0).len();
        let mdat_data_start = (ftyp.len() + moov_len + 8) as u64;
        let moov = build_moov(mdat_data_start);
        let fill_byte = if is_video { 0xA5u8 } else { 0x5Au8 };
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| fill_byte.wrapping_add((i & 0x3F) as u8))
            .collect();
        let mdat = fb_iso_box(b"mdat", &payload);
        [ftyp, moov, mdat].concat()
    };

    let overhead = build(0).len();
    let result = build(exact_total_bytes - overhead);
    assert_eq!(result.len(), exact_total_bytes);
    result
}

#[tokio::test]
async fn facebook_fbcdn_estimated_size_dash_video_and_companion_audio_succeed() {
    let video_mp4 = Arc::new(build_exact_len_progressive_mp4(true, 262_144));
    let audio_mp4 = Arc::new(build_exact_len_progressive_mp4(false, 196_608));
    let expected_video_sha = sha256_hex(&video_mp4);

    let video_range_hits = Arc::new(AtomicUsize::new(0));
    let audio_range_hits = Arc::new(AtomicUsize::new(0));
    let seen_queries = Arc::new(Mutex::new(Vec::<String>::new()));

    let v_data = video_mp4.clone();
    let a_data = audio_mp4.clone();
    let v_hits = video_range_hits.clone();
    let a_hits = audio_range_hits.clone();
    let q_log_v = seen_queries.clone();
    let q_log_a = seen_queries.clone();

    let r416_payload = Arc::new(
        (0..32_768)
            .map(|i| ((i * 19 + 5) & 0xFF) as u8)
            .collect::<Vec<u8>>(),
    );
    let r416_data = r416_payload.clone();
    let unranged_206_payload = Arc::new(
        (0..16_384)
            .map(|i| ((i * 23 + 7) & 0xFF) as u8)
            .collect::<Vec<u8>>(),
    );
    let unranged_206_data = unranged_206_payload.clone();

    let router = Router::new()
        .route(
            "/fb_video.mp4",
            any(move |req: Request<Body>| {
                let data = v_data.clone();
                let hits = v_hits.clone();
                let q_log = q_log_v.clone();
                async move {
                    let query = req.uri().query().unwrap_or("").to_string();
                    q_log.lock().unwrap().push(query);
                    let total = data.len();
                    if let Some((start, end)) = parse_range_header(req.headers(), total) {
                        if end > start {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .body(Body::from(data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/fb_audio.m4a",
            any(move |req: Request<Body>| {
                let data = a_data.clone();
                let hits = a_hits.clone();
                let q_log = q_log_a.clone();
                async move {
                    let query = req.uri().query().unwrap_or("").to_string();
                    q_log.lock().unwrap().push(query);
                    let total = data.len();
                    if let Some((start, end)) = parse_range_header(req.headers(), total) {
                        if end > start {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(
                                http::header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(http::header::CONTENT_LENGTH, end - start + 1)
                            .body(Body::from(data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::CONTENT_LENGTH, total)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/r416.bin",
            any(move |req: Request<Body>| {
                let data = r416_data.clone();
                async move {
                    let total = data.len();
                    let range_hdr = req
                        .headers()
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if range_hdr == "bytes=0-0" {
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(http::header::ACCEPT_RANGES, "bytes")
                            .header(http::header::CONTENT_RANGE, format!("bytes 0-0/{total}"))
                            .header(http::header::CONTENT_LENGTH, 1)
                            .body(Body::from(vec![data[0]]))
                            .unwrap();
                    }
                    if !range_hdr.is_empty() {
                        return Response::builder()
                            .status(StatusCode::RANGE_NOT_SATISFIABLE)
                            .header(http::header::CONTENT_RANGE, format!("bytes */{total}"))
                            .body(Body::empty())
                            .unwrap();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(http::header::CONTENT_LENGTH, total)
                        .body(Body::from(data.as_ref().clone()))
                        .unwrap()
                }
            }),
        )
        .route(
            "/unranged-206.bin",
            any(move |req: Request<Body>| {
                let data = unranged_206_data.clone();
                async move {
                    let total = data.len();
                    if req.headers().get(http::header::RANGE).is_some() {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap();
                    }
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            http::header::CONTENT_RANGE,
                            format!("bytes 0-{}/{total}", total - 1),
                        )
                        .header(http::header::CONTENT_LENGTH, total)
                        .body(Body::from(data.as_ref().clone()))
                        .unwrap()
                }
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::default();
    let policy = loopback_policy(cfg.clone());
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(policy.clone(), pool.clone(), relay.clone());
    let pp = DownloadPostProcessor::new(policy)
        .with_disk_pool(pool)
        .with_relay_hub(relay);

    // 1. Overestimated Facebook DASH video (11_880_000 vs 262_144) + overestimated companion audio (950_000 vs 196_608)
    let mut item_dash = DownloadItem {
        url: format!(
            "http://{addr}/fb_video.mp4?efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfMTA4MHBfaGcyNjQifQ==&bytestart=0&byteend=65535&alr=yes"
        ),
        file_name: "facebook_reel.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        total_bytes: 11_880_000,
        audio_companion_url: format!(
            "http://{addr}/fb_audio.m4a?efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfYXVkaW8ifQ==&bytestart=0&byteend=32767&alr=yes"
        ),
        audio_companion_bytes: 950_000,
        max_connections: 4,
        ..Default::default()
    };

    let stage1 = engine
        .download_item(&mut item_dash, CancellationToken::new(), None)
        .await
        .expect("fresh download must replace bitrate estimate with authoritative probe size");
    assert_eq!(stage1.total_bytes, 262_144);
    assert_eq!(item_dash.total_bytes, 262_144);
    assert_eq!(std::fs::read(&stage1.target_path).unwrap(), *video_mp4);
    assert!(
        video_range_hits.load(Ordering::Relaxed) >= 1,
        "expected HTTP 206 range fetch for Facebook DASH video"
    );

    let post = pp
        .process(
            &mut item_dash,
            &mut cfg,
            &stage1.target_path,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect("parallel companion audio with estimated size must probe and mux cleanly");
    assert!(post.final_path.is_file());
    assert!(post.mux_outcome.is_some());
    assert!(
        audio_range_hits.load(Ordering::Relaxed) >= 2,
        "expected parallel HTTP 206 range fetches for companion audio"
    );

    // Verify bytestart/byteend/alr were stripped and raw base64 efg=...== survived intact on wire
    for q in seen_queries.lock().unwrap().iter() {
        assert!(!q.contains("bytestart="), "bytestart leaked on wire: {q}");
        assert!(!q.contains("byteend="), "byteend leaked on wire: {q}");
        assert!(!q.contains("alr="), "alr leaked on wire: {q}");
        assert!(
            q.contains("=="),
            "base64 efg== padding corrupted on wire: {q}"
        );
    }

    // 2. Underestimated bitrate estimate (240_000 vs 262_144) on standalone video download
    let mut item_under = DownloadItem {
        url: format!(
            "http://{addr}/fb_video.mp4?efg=eyJ2ZW5jb2RlX3RhZyI6ImRhc2hfdjRfMTA4MHBfaGcyNjQifQ==&bytestart=0&byteend=65535"
        ),
        file_name: "facebook_under.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        total_bytes: 240_000,
        max_connections: 4,
        ..Default::default()
    };
    let under_out = engine
        .download_item(&mut item_under, CancellationToken::new(), None)
        .await
        .expect("underestimated fresh download succeeds with exact server bytes");
    assert_eq!(under_out.total_bytes, 262_144);
    assert_eq!(under_out.sha256_hex, expected_video_sha);
    assert_eq!(std::fs::read(&under_out.target_path).unwrap(), *video_mp4);

    // 3. HTTP 416 at 0 downloaded bytes falls back cleanly to un-ranged single-stream 200 OK
    let mut item_416 = DownloadItem {
        url: format!("http://{addr}/r416.bin"),
        file_name: "r416.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 2,
        ..Default::default()
    };
    let out_416 = engine
        .download_item(&mut item_416, CancellationToken::new(), None)
        .await
        .expect("HTTP 416 at 0 bytes falls back to un-ranged single-stream GET");
    assert!(out_416.fell_back_to_single_stream);
    assert_eq!(out_416.total_bytes, r416_payload.len() as u64);
    assert_eq!(std::fs::read(&out_416.target_path).unwrap(), *r416_payload);

    // 4. Non-resumable full-range HTTP 206 starting at offset 0 is accepted cleanly
    let mut item_u206 = DownloadItem {
        url: format!("http://{addr}/unranged-206.bin"),
        file_name: "unranged_206.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };
    let out_u206 = engine
        .download_item(&mut item_u206, CancellationToken::new(), None)
        .await
        .expect("full-range HTTP 206 starting at 0 without Range header succeeds");
    assert_eq!(out_u206.total_bytes, unranged_206_payload.len() as u64);
    assert_eq!(
        std::fs::read(&out_u206.target_path).unwrap(),
        *unranged_206_payload
    );
}
