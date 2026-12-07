use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::{any, get};
use bytes::Bytes;
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use futures_util::stream;
use mhs_core::error::MhsError;
use mhs_core::models::{AppConfig, DownloadItem, DownloadStatus, SegmentChunk};
use mhs_core::secret::SecretString;
use mhs_muxer::detect::{ContainerKind, inspect_media_file};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use zip::write::SimpleFileOptions;

use mhs_engine::{
    BrowserRelayHub, DownloadPostProcessor, DynamicSegmentEngine, FtpDownloader, FtpTlsMode,
    HlsDownloader, OverlappedDiskPool, QueueScheduler, TransferProgress,
    compute_retry_backoff_secs, current_quota_window_bytes, is_quota_exceeded,
    is_remote_sync_update_available, is_safe_hls_subresource_uri, next_scheduled_wake_time,
    record_quota_bytes, resolve_canonical_queue_name, validate_ftp_url,
    validate_post_queue_command,
};
use mhs_net::{LoopbackPolicy, NetworkPolicyManager, NicBindingManager, PrivateNetworkPolicy};
use mhs_storage::SecretsVault;

fn loopback_policy(cfg: AppConfig) -> Arc<NetworkPolicyManager> {
    let nic = Arc::new(NicBindingManager::new(""));
    NetworkPolicyManager::with_components(cfg, nic, LoopbackPolicy::AllowLoopbackLiteral)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

async fn start_axum_server(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    addr
}

// ---------------------------------------------------------------------------
// Minimal Synthetic ISO-BMFF Builders (progressive + fMP4 init/media segments)
// ---------------------------------------------------------------------------

fn iso_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

fn iso_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.push(((flags >> 16) & 0xFF) as u8);
    body.push(((flags >> 8) & 0xFF) as u8);
    body.push((flags & 0xFF) as u8);
    body.extend_from_slice(payload);
    iso_box(fourcc, &body)
}

fn ftyp_box() -> Vec<u8> {
    iso_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41")
}

fn build_tkhd(track_id: u32, width: u16, height: u16) -> Vec<u8> {
    let mut p = vec![0u8; 80];
    p[8..12].copy_from_slice(&track_id.to_be_bytes());
    p[72..76].copy_from_slice(&((width as u32) << 16).to_be_bytes());
    p[76..80].copy_from_slice(&((height as u32) << 16).to_be_bytes());
    iso_full_box(b"tkhd", 0, 3, &p)
}

fn build_mdhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut p = vec![0u8; 20];
    p[8..12].copy_from_slice(&timescale.to_be_bytes());
    p[12..16].copy_from_slice(&duration.to_be_bytes());
    p[16..18].copy_from_slice(&0x55C4u16.to_be_bytes());
    iso_full_box(b"mdhd", 0, 0, &p)
}

fn build_hdlr(handler: &[u8; 4]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(handler);
    p.extend_from_slice(&[0u8; 12]);
    p.extend_from_slice(b"Handler\0");
    iso_full_box(b"hdlr", 0, 0, &p)
}

fn build_video_stsd(fourcc: &[u8; 4], width: u16, height: u16) -> Vec<u8> {
    let mut entry = Vec::new();
    entry.extend_from_slice(&[0u8; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 16]);
    entry.extend_from_slice(&width.to_be_bytes());
    entry.extend_from_slice(&height.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&0u32.to_be_bytes());
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 32]);
    entry.extend_from_slice(&0x0018u16.to_be_bytes());
    entry.extend_from_slice(&(-1i16).to_be_bytes());
    let sample_entry = iso_box(fourcc, &entry);
    let mut stsd = Vec::new();
    stsd.extend_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&sample_entry);
    iso_full_box(b"stsd", 0, 0, &stsd)
}

fn build_esds_box(asc: &[u8]) -> Vec<u8> {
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
    esds.extend_from_slice(asc);
    iso_full_box(b"esds", 0, 0, &esds)
}

fn build_audio_stsd(
    fourcc: &[u8; 4],
    channels: u16,
    sample_rate: u32,
    asc: Option<&[u8]>,
) -> Vec<u8> {
    let mut entry = Vec::new();
    entry.extend_from_slice(&[0u8; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 8]);
    entry.extend_from_slice(&channels.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&0u32.to_be_bytes());
    entry.extend_from_slice(&(sample_rate << 16).to_be_bytes());
    if let Some(asc_bytes) = asc {
        entry.extend_from_slice(&build_esds_box(asc_bytes));
    }
    let sample_entry = iso_box(fourcc, &entry);
    let mut stsd = Vec::new();
    stsd.extend_from_slice(&1u32.to_be_bytes());
    stsd.extend_from_slice(&sample_entry);
    iso_full_box(b"stsd", 0, 0, &stsd)
}

fn build_fmp4_init_segment(track_id: u32, is_video: bool) -> Vec<u8> {
    let ftyp = ftyp_box();
    let tkhd = if is_video {
        build_tkhd(track_id, 1280, 720)
    } else {
        build_tkhd(track_id, 0, 0)
    };
    let mdhd = build_mdhd(if is_video { 90_000 } else { 48_000 }, 0);
    let hdlr = build_hdlr(if is_video { b"vide" } else { b"soun" });
    let stsd = if is_video {
        build_video_stsd(b"avc1", 1280, 720)
    } else {
        build_audio_stsd(b"mp4a", 2, 48_000, Some(&[0x11, 0x90]))
    };
    let stbl = iso_box(b"stbl", &stsd);
    let minf = iso_box(b"minf", &stbl);
    let mdia = iso_box(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = iso_box(b"trak", &[tkhd, mdia].concat());

    let mut trex_p = Vec::new();
    trex_p.extend_from_slice(&track_id.to_be_bytes());
    trex_p.extend_from_slice(&1u32.to_be_bytes());
    trex_p.extend_from_slice(&1024u32.to_be_bytes());
    trex_p.extend_from_slice(&0u32.to_be_bytes());
    trex_p.extend_from_slice(&0u32.to_be_bytes());
    let mvex = iso_box(b"mvex", &iso_full_box(b"trex", 0, 0, &trex_p));
    let moov = iso_box(b"moov", &[trak, mvex].concat());
    [ftyp, moov].concat()
}

fn build_fmp4_media_segment(seq: u32, track_id: u32, samples: &[Vec<u8>], dur: u32) -> Vec<u8> {
    let mfhd = iso_full_box(b"mfhd", 0, 0, &seq.to_be_bytes());
    let tfhd = iso_full_box(b"tfhd", 0, 0x02_0000, &track_id.to_be_bytes());
    let trun_flags = 0x000001u32 | 0x000100u32 | 0x000200u32;
    let build_trun = |data_offset: i32| -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        p.extend_from_slice(&data_offset.to_be_bytes());
        for s in samples {
            p.extend_from_slice(&dur.to_be_bytes());
            p.extend_from_slice(&(s.len() as u32).to_be_bytes());
        }
        iso_full_box(b"trun", 1, trun_flags, &p)
    };
    let dummy_moof = iso_box(
        b"moof",
        &[
            mfhd.clone(),
            iso_box(b"traf", &[tfhd.clone(), build_trun(0)].concat()),
        ]
        .concat(),
    );
    let data_offset = (dummy_moof.len() + 8) as i32;
    let real_moof = iso_box(
        b"moof",
        &[
            mfhd,
            iso_box(b"traf", &[tfhd, build_trun(data_offset)].concat()),
        ]
        .concat(),
    );
    let mut mdat_payload = Vec::new();
    for s in samples {
        mdat_payload.extend_from_slice(s);
    }
    let mdat = iso_box(b"mdat", &mdat_payload);
    [real_moof, mdat].concat()
}

fn build_progressive_single_track_mp4(is_video: bool, payload: &[u8]) -> Vec<u8> {
    let ftyp = ftyp_box();
    let tkhd = if is_video {
        build_tkhd(1, 1280, 720)
    } else {
        build_tkhd(2, 0, 0)
    };
    let mdhd = build_mdhd(if is_video { 90_000 } else { 48_000 }, 3000);
    let hdlr = build_hdlr(if is_video { b"vide" } else { b"soun" });
    let stsd = if is_video {
        build_video_stsd(b"avc1", 1280, 720)
    } else {
        build_audio_stsd(b"mp4a", 2, 48_000, Some(&[0x11, 0x90]))
    };

    let mut stts_p = Vec::new();
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&1u32.to_be_bytes());
    stts_p.extend_from_slice(&3000u32.to_be_bytes());
    let stts = iso_full_box(b"stts", 0, 0, &stts_p);

    let mut stsc_p = Vec::new();
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    stsc_p.extend_from_slice(&1u32.to_be_bytes());
    let stsc = iso_full_box(b"stsc", 0, 0, &stsc_p);

    let mut stsz_p = Vec::new();
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&1u32.to_be_bytes());
    stsz_p.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let stsz = iso_full_box(b"stsz", 0, 0, &stsz_p);

    let build_moov = |mdat_data_start: u64| -> Vec<u8> {
        let mut stco_p = Vec::new();
        stco_p.extend_from_slice(&1u32.to_be_bytes());
        stco_p.extend_from_slice(&(mdat_data_start as u32).to_be_bytes());
        let stco = iso_full_box(b"stco", 0, 0, &stco_p);
        let stbl = iso_box(
            b"stbl",
            &[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco].concat(),
        );
        let minf = iso_box(b"minf", &stbl);
        let mdia = iso_box(b"mdia", &[mdhd.clone(), hdlr.clone(), minf].concat());
        let trak = iso_box(b"trak", &[tkhd.clone(), mdia].concat());
        iso_box(b"moov", &trak)
    };

    let moov_len = build_moov(0).len();
    let mdat_data_start = (ftyp.len() + moov_len + 8) as u64;
    let moov = build_moov(mdat_data_start);
    let mdat = iso_box(b"mdat", payload);
    [ftyp, moov, mdat].concat()
}

fn build_drm_pssh_mp4() -> Vec<u8> {
    let ftyp = ftyp_box();
    let pssh = iso_full_box(b"pssh", 0, 0, &[0xAB; 24]);
    let tkhd = build_tkhd(1, 1280, 720);
    let mdhd = build_mdhd(90_000, 3000);
    let hdlr = build_hdlr(b"vide");
    let stsd = build_video_stsd(b"encv", 1280, 720);
    let stbl = iso_box(b"stbl", &stsd);
    let minf = iso_box(b"minf", &stbl);
    let mdia = iso_box(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = iso_box(b"trak", &[tkhd, mdia].concat());
    let moov = iso_box(b"moov", &[trak, pssh].concat());
    [ftyp, moov].concat()
}

// ---------------------------------------------------------------------------
// 1. HLS Tests: Encrypted rejection, SSRF checks, Master + Audio + Parallel Pool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn hls_rejects_encrypted_ext_x_key_and_ssrf_subresources() {
    let router = Router::new()
        .route(
            "/encrypted.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/k\"\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n"
            }),
        )
        .route(
            "/session_encrypted.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"https://example.com/sk\"\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nlow.m3u8\n"
            }),
        )
        .route(
            "/sneaky_method_none.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/?METHOD=NONE\"\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n"
            }),
        )
        .route(
            "/ssrf_segment.m3u8",
            get(|| async {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nhttp://169.254.169.254/latest/meta-data/\n#EXT-X-ENDLIST\n"
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let policy = loopback_policy(AppConfig::default());
    let downloader = HlsDownloader::new(policy);

    for ep in [
        "/encrypted.m3u8",
        "/session_encrypted.m3u8",
        "/sneaky_method_none.m3u8",
    ] {
        let mut item = DownloadItem {
            url: format!("http://{addr}{ep}"),
            file_name: "drm_video.ts".into(),
            save_directory: tmp.path().to_string_lossy().into_owned(),
            is_hls_stream: true,
            ..Default::default()
        };
        let err = downloader
            .download_item(&mut item, CancellationToken::new(), None)
            .await
            .expect_err("encrypted HLS must fail with DrmProtected");
        assert!(
            matches!(err, MhsError::DrmProtected(_)),
            "expected MhsError::DrmProtected for {ep}, got {err:?}"
        );
    }

    let mut ssrf_item = DownloadItem {
        url: format!("http://{addr}/ssrf_segment.m3u8"),
        file_name: "ssrf_video.ts".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        is_hls_stream: true,
        ..Default::default()
    };
    let ssrf_err = downloader
        .download_item(&mut ssrf_item, CancellationToken::new(), None)
        .await
        .expect_err("metadata SSRF segment must be blocked");
    assert!(
        matches!(ssrf_err, MhsError::SsrfBlocked(_)),
        "expected MhsError::SsrfBlocked, got {ssrf_err:?}"
    );
}

#[tokio::test]
async fn hls_parallel_master_variant_and_companion_audio_muxes_fmp4_to_mp4() {
    let v_init = Arc::new(build_fmp4_init_segment(1, true));
    let v_segs: Arc<Vec<Vec<u8>>> = Arc::new(
        (1..=4u32)
            .map(|seq| {
                let sample = vec![(seq as u8).wrapping_mul(17); 256];
                build_fmp4_media_segment(seq, 1, &[sample], 3000)
            })
            .collect(),
    );

    let a_init = Arc::new(build_fmp4_init_segment(2, false));
    let a_segs: Arc<Vec<Vec<u8>>> = Arc::new(
        (1..=3u32)
            .map(|seq| {
                let sample = vec![(seq as u8).wrapping_mul(31); 128];
                build_fmp4_media_segment(seq, 2, &[sample], 1024)
            })
            .collect(),
    );

    let seg0_attempts = Arc::new(AtomicUsize::new(0));
    let v_init_c = v_init.clone();
    let v_segs_c = v_segs.clone();
    let a_init_c = a_init.clone();
    let a_segs_c = a_segs.clone();
    let seg0_att_c = seg0_attempts.clone();

    let router = Router::new()
        .route(
            "/master.m3u8",
            get(|| async {
                concat!(
                    "#EXTM3U\n",
                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/media.m3u8\"\n",
                    "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Alt\",DEFAULT=NO,URI=\"audio/alt.m3u8\"\n",
                    "#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"aud\"\n",
                    "low/video.m3u8\n",
                    "#EXT-X-STREAM-INF:BANDWIDTH=2500000,AUDIO=\"aud\"\n",
                    "high/video.m3u8\n",
                )
            }),
        )
        .route(
            "/high/video.m3u8",
            get(|| async {
                concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:7\n",
                    "#EXT-X-KEY:METHOD=NONE\n",
                    "#EXT-X-MAP:URI=\"init.mp4\"\n",
                    "#EXTINF:2.0,\nseg0.m4s\n",
                    "#EXTINF:2.0,\nseg1.m4s\n",
                    "#EXTINF:2.0,\nseg2.m4s\n",
                    "#EXTINF:2.0,\nseg3.m4s\n",
                    "#EXT-X-ENDLIST\n",
                )
            }),
        )
        .route(
            "/audio/media.m3u8",
            get(|| async {
                concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:7\n",
                    "#EXT-X-MAP:URI=\"init.mp4\"\n",
                    "#EXTINF:2.0,\na0.m4s\n",
                    "#EXTINF:2.0,\na1.m4s\n",
                    "#EXTINF:2.0,\na2.m4s\n",
                    "#EXT-X-ENDLIST\n",
                )
            }),
        )
        .route(
            "/high/init.mp4",
            get(move || {
                let d = v_init_c.clone();
                async move { d.as_ref().clone() }
            }),
        )
        .route(
            "/high/{seg}",
            get(move |axum::extract::Path(seg): axum::extract::Path<String>| {
                let vs = v_segs_c.clone();
                let att = seg0_att_c.clone();
                async move {
                    let idx = match seg.as_str() {
                        "seg0.m4s" => {
                            if att.fetch_add(1, Ordering::SeqCst) == 0 {
                                return Response::builder()
                                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                                    .body(Body::empty())
                                    .unwrap();
                            }
                            0
                        }
                        "seg1.m4s" => 1,
                        "seg2.m4s" => 2,
                        "seg3.m4s" => 3,
                        _ => {
                            return Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Body::empty())
                                .unwrap();
                        }
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(vs[idx].clone()))
                        .unwrap()
                }
            }),
        )
        .route(
            "/audio/init.mp4",
            get(move || {
                let d = a_init_c.clone();
                async move { d.as_ref().clone() }
            }),
        )
        .route(
            "/audio/{seg}",
            get(move |axum::extract::Path(seg): axum::extract::Path<String>| {
                let asg = a_segs_c.clone();
                async move {
                    let idx = match seg.as_str() {
                        "a0.m4s" => 0,
                        "a1.m4s" => 1,
                        "a2.m4s" => 2,
                        _ => {
                            return Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Body::empty())
                                .unwrap();
                        }
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(asg[idx].clone()))
                        .unwrap()
                }
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let policy = loopback_policy(AppConfig::default());
    let downloader = HlsDownloader::new(policy);

    let mut item = DownloadItem {
        url: format!("http://{addr}/master.m3u8"),
        file_name: "movie.m3u8".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        is_hls_stream: true,
        max_connections: 4,
        ..Default::default()
    };

    let outcome = downloader
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("HLS master + companion audio download succeeds");

    assert!(
        seg0_attempts.load(Ordering::SeqCst) >= 2,
        "expected transient retry on seg0"
    );
    assert!(outcome.is_fmp4);
    assert!(outcome.muxed_audio);
    assert_eq!(
        outcome.target_path.extension().and_then(|e| e.to_str()),
        Some("mp4"),
        "expected .m3u8 rewrite to .mp4"
    );
    assert!(outcome.target_path.exists());

    let probe = inspect_media_file(&outcome.target_path).unwrap();
    assert_eq!(probe.container, ContainerKind::Mp4);
    assert!(probe.has_video, "muxed output must contain video track");
    assert!(probe.has_audio, "muxed output must contain audio track");
    assert!(!probe.is_encrypted_drm);

    let file_bytes = std::fs::read(&outcome.target_path).unwrap();
    assert_eq!(outcome.total_bytes, file_bytes.len() as u64);
    assert_eq!(outcome.sha256_hex, sha256_hex(&file_bytes));
    assert_eq!(item.status(), DownloadStatus::Completed);

    // MotW ADS written on Windows
    let ads_path = format!("{}:Zone.Identifier", outcome.target_path.display());
    let motw = std::fs::read_to_string(&ads_path).expect("Zone.Identifier ADS written");
    assert!(motw.contains("ZoneId=3"));

    // No temp segment directories left behind
    let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp HLS directories must be cleaned: {leftovers:?}"
    );
}

#[tokio::test]
async fn hls_rolling_and_explicit_byterange_assembly() {
    let combined = Arc::new((0..90u8).collect::<Vec<u8>>());
    let data_c = combined.clone();

    let router = Router::new()
        .route(
            "/ranges.m3u8",
            get(|| async {
                concat!(
                    "#EXTM3U\n",
                    "#EXT-X-VERSION:4\n",
                    "#EXT-X-BYTERANGE:30@0\nmedia.ts\n",
                    "#EXT-X-BYTERANGE:30\nmedia.ts\n",
                    "#EXT-X-BYTERANGE:30\nmedia.ts\n",
                    "#EXT-X-ENDLIST\n",
                )
            }),
        )
        .route(
            "/media.ts",
            get(move |headers: axum::http::HeaderMap| {
                let d = data_c.clone();
                async move {
                    if let Some(raw) = headers
                        .get(http::header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        && let Some((s, e)) =
                            raw.strip_prefix("bytes=").and_then(|r| r.split_once('-'))
                    {
                        let start: usize = s.parse().unwrap();
                        let end: usize = e.parse().unwrap();
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .body(Body::from(d[start..=end].to_vec()))
                            .unwrap();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(d.as_ref().clone()))
                        .unwrap()
                }
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let downloader = HlsDownloader::new(loopback_policy(AppConfig::default()));
    let mut item = DownloadItem {
        url: format!("http://{addr}/ranges.m3u8"),
        file_name: "ranges.ts".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        is_hls_stream: true,
        max_connections: 3,
        ..Default::default()
    };
    let out = downloader
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("byterange HLS succeeds");
    assert_eq!(std::fs::read(&out.target_path).unwrap(), *combined);
}

// ---------------------------------------------------------------------------
// 2. FTP Tests: SIZE, MDTM, PASV/EPSV, REST Multi-Segment + Injection Reject
// ---------------------------------------------------------------------------

struct MockFtpStats {
    size_cmds: AtomicUsize,
    mdtm_cmds: AtomicUsize,
    pasv_cmds: AtomicUsize,
    epsv_cmds: AtomicUsize,
    rest_offsets: Mutex<Vec<u64>>,
    retr_count: AtomicUsize,
}

async fn start_mock_ftp_server(
    payload: Arc<Vec<u8>>,
    reject_epsv: bool,
    malicious_pasv_ip: Option<Ipv4Addr>,
) -> (SocketAddr, Arc<MockFtpStats>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(MockFtpStats {
        size_cmds: AtomicUsize::new(0),
        mdtm_cmds: AtomicUsize::new(0),
        pasv_cmds: AtomicUsize::new(0),
        epsv_cmds: AtomicUsize::new(0),
        rest_offsets: Mutex::new(Vec::new()),
        retr_count: AtomicUsize::new(0),
    });

    let stats_srv = stats.clone();
    tokio::spawn(async move {
        loop {
            let Ok((ctrl, _)) = listener.accept().await else {
                break;
            };
            let data = payload.clone();
            let st = stats_srv.clone();
            tokio::spawn(async move {
                let (r, mut w) = ctrl.into_split();
                let mut reader = BufReader::new(r);
                let _ = w.write_all(b"220 Mock FTP Server Ready\r\n").await;

                let mut line = String::new();
                let mut rest_offset: u64 = 0;
                let mut pending_data_listener: Option<TcpListener> = None;

                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    let (cmd, arg) = match trimmed.split_once(' ') {
                        Some((c, a)) => (c.to_ascii_uppercase(), a.trim()),
                        None => (trimmed.to_ascii_uppercase(), ""),
                    };

                    match cmd.as_str() {
                        "USER" => {
                            let _ = w.write_all(b"331 Password required\r\n").await;
                        }
                        "PASS" => {
                            let _ = w.write_all(b"230 Login successful\r\n").await;
                        }
                        "TYPE" => {
                            let _ = w.write_all(b"200 Switching to Binary mode\r\n").await;
                        }
                        "SIZE" => {
                            st.size_cmds.fetch_add(1, Ordering::SeqCst);
                            let resp = format!("213 {}\r\n", data.len());
                            let _ = w.write_all(resp.as_bytes()).await;
                        }
                        "MDTM" => {
                            st.mdtm_cmds.fetch_add(1, Ordering::SeqCst);
                            let _ = w.write_all(b"213 20240615123045\r\n").await;
                        }
                        "EPSV" => {
                            st.epsv_cmds.fetch_add(1, Ordering::SeqCst);
                            if reject_epsv {
                                let _ = w.write_all(b"502 EPSV not implemented\r\n").await;
                            } else {
                                let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let dport = dl.local_addr().unwrap().port();
                                pending_data_listener = Some(dl);
                                let resp =
                                    format!("229 Entering Extended Passive Mode (|||{dport}|)\r\n");
                                let _ = w.write_all(resp.as_bytes()).await;
                            }
                        }
                        "PASV" => {
                            st.pasv_cmds.fetch_add(1, Ordering::SeqCst);
                            if let Some(bad_ip) = malicious_pasv_ip {
                                let [a, b, c, d] = bad_ip.octets();
                                let resp = format!(
                                    "227 Entering Passive Mode ({a},{b},{c},{d},80,10)\r\n"
                                );
                                let _ = w.write_all(resp.as_bytes()).await;
                            } else {
                                let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                                let dport = dl.local_addr().unwrap().port();
                                pending_data_listener = Some(dl);
                                let p1 = dport >> 8;
                                let p2 = dport & 0xFF;
                                let resp =
                                    format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2})\r\n");
                                let _ = w.write_all(resp.as_bytes()).await;
                            }
                        }
                        "REST" => {
                            rest_offset = arg.parse::<u64>().unwrap_or(0);
                            st.rest_offsets.lock().unwrap().push(rest_offset);
                            let resp = format!("350 Restarting at {rest_offset}\r\n");
                            let _ = w.write_all(resp.as_bytes()).await;
                        }
                        "RETR" => {
                            st.retr_count.fetch_add(1, Ordering::SeqCst);
                            let Some(dl) = pending_data_listener.take() else {
                                let _ = w.write_all(b"425 Use PASV or EPSV first\r\n").await;
                                continue;
                            };
                            let _ = w
                                .write_all(b"150 Opening BINARY mode data connection\r\n")
                                .await;
                            if let Ok((mut ds, _)) = dl.accept().await {
                                let start = (rest_offset as usize).min(data.len());
                                let _ = ds.write_all(&data[start..]).await;
                                let _ = ds.shutdown().await;
                            }
                            rest_offset = 0;
                            let _ = w.write_all(b"226 Transfer complete\r\n").await;
                        }
                        "QUIT" => {
                            let _ = w.write_all(b"221 Goodbye\r\n").await;
                            break;
                        }
                        _ => {
                            let _ = w.write_all(b"500 Unknown command\r\n").await;
                        }
                    }
                }
            });
        }
    });

    (addr, stats)
}

#[tokio::test]
async fn ftp_multi_segment_transfer_with_size_mdtm_pasv_epsv_rest_and_injection_guard() {
    // 768 KiB payload (>= 524_288 threshold for multi-segment FTP)
    let payload_len = 768 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new(
        (0..payload_len)
            .map(|i| ((i.wrapping_mul(97) ^ (i >> 5)) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&payload);

    // 1. Test PASV fallback (reject_epsv = true) + 4-connection REST multi-segment transfer
    let (addr_pasv, stats_pasv) = start_mock_ftp_server(payload.clone(), true, None).await;
    let tmp = tempfile::tempdir().unwrap();
    let disk_pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let policy = loopback_policy(AppConfig::default());
    let ftp = FtpDownloader::new(policy.clone(), disk_pool.clone());

    let mut item = DownloadItem {
        url: format!("ftp://{addr_pasv}/archive/big.bin"),
        file_name: "big.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auth_user: "alice".into(),
        auth_password: SecretString::new_plain("s3cr3t".into()),
        max_connections: 4,
        ..Default::default()
    };

    let outcome = ftp
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect("multi-segment PASV FTP download succeeds");

    assert!(outcome.used_multi_segment);
    assert_eq!(outcome.segments_used, 4);
    assert_eq!(outcome.total_bytes, payload_len as u64);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert_eq!(
        std::fs::read(&outcome.target_path).unwrap(),
        *payload,
        "FTP multi-segment output must be byte-identical"
    );
    assert!(!tmp.path().join("big.bin.mhs.part").exists());
    assert!(stats_pasv.size_cmds.load(Ordering::SeqCst) >= 1);
    assert!(stats_pasv.mdtm_cmds.load(Ordering::SeqCst) >= 1);
    assert!(stats_pasv.pasv_cmds.load(Ordering::SeqCst) >= 4);
    assert!(!item.server_last_modified.is_empty());
    for seg in &item.segments {
        assert_eq!(
            seg.start_byte % 4096,
            0,
            "FTP segments must be 4 KiB aligned"
        );
    }
    let rests = stats_pasv.rest_offsets.lock().unwrap().clone();
    assert!(
        rests.iter().any(|&off| off > 0),
        "expected non-zero REST offsets, got {rests:?}"
    );

    // 2. Test EPSV mode when server supports EPSV
    let (addr_epsv, stats_epsv) = start_mock_ftp_server(payload.clone(), false, None).await;
    let probe = ftp
        .probe_url(
            &format!("ftp://{addr_epsv}/archive/big.bin"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("FTP probe succeeds");
    assert_eq!(probe.content_length, Some(payload_len as u64));
    assert!(probe.accepts_ranges);
    assert_eq!(
        probe.last_modified.as_deref(),
        Some("Sat, 15 Jun 2024 12:30:45 GMT")
    );

    let mut item_epsv = DownloadItem {
        url: format!("ftp://{addr_epsv}/archive/big2.bin"),
        file_name: "big2.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 2,
        ..Default::default()
    };
    let out_epsv = ftp
        .download_item(&mut item_epsv, CancellationToken::new(), None)
        .await
        .expect("EPSV FTP download succeeds");
    assert_eq!(out_epsv.sha256_hex, expected_sha);
    assert!(stats_epsv.epsv_cmds.load(Ordering::SeqCst) >= 2);

    // 3. CRLF command injection rejection (in path, percent-encoded URL, auth_user, auth_password)
    for bad_url in [
        format!("ftp://{addr_epsv}/bad%0d%0aQUIT.bin"),
        format!("ftp://user%0d%0aQUIT:pass@{addr_epsv}/file.bin"),
        format!("ftp://{addr_epsv}/bad\r\nDELE%20x"),
    ] {
        let mut bad_item = DownloadItem {
            url: bad_url,
            file_name: "bad.bin".into(),
            save_directory: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        assert!(
            ftp.download_item(&mut bad_item, CancellationToken::new(), None)
                .await
                .is_err(),
            "CRLF command injection in FTP URL must be rejected"
        );
    }

    let mut bad_user_item = DownloadItem {
        url: format!("ftp://{addr_epsv}/file.bin"),
        file_name: "bad2.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auth_user: "evil\r\nUSER root".into(),
        ..Default::default()
    };
    assert!(
        ftp.download_item(&mut bad_user_item, CancellationToken::new(), None)
            .await
            .is_err(),
        "CRLF command injection in auth_user must be rejected"
    );

    let mut bad_pass_item = DownloadItem {
        url: format!("ftp://{addr_epsv}/file.bin"),
        file_name: "bad3.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auth_user: "alice".into(),
        auth_password: SecretString::new_plain("pass\nQUIT".into()),
        ..Default::default()
    };
    assert!(
        ftp.download_item(&mut bad_pass_item, CancellationToken::new(), None)
            .await
            .is_err(),
        "CRLF command injection in auth_password must be rejected"
    );

    // 4. SSRF protection against malicious PASV IP bounce (169.254.169.254)
    let (addr_bad_pasv, _) = start_mock_ftp_server(
        payload.clone(),
        true,
        Some(Ipv4Addr::new(169, 254, 169, 254)),
    )
    .await;
    let mut bounce_item = DownloadItem {
        url: format!("ftp://{addr_bad_pasv}/file.bin"),
        file_name: "bounce.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };
    let bounce_err = ftp
        .download_item(&mut bounce_item, CancellationToken::new(), None)
        .await
        .expect_err("malicious PASV SSRF bounce must be rejected");
    assert!(
        matches!(bounce_err, MhsError::SsrfBlocked(_)),
        "expected SsrfBlocked on PASV metadata bounce, got {bounce_err:?}"
    );

    // 5. FTPS/FTPES scheme validation
    let (u_ftps, m_ftps) = validate_ftp_url("ftps://files.example.com/pub/a.bin").unwrap();
    assert_eq!(m_ftps, FtpTlsMode::Implicit);
    assert_eq!(u_ftps.scheme(), "ftps");
    let (u_ftpes, m_ftpes) = validate_ftp_url("ftpes://files.example.com/pub/a.bin").unwrap();
    assert_eq!(m_ftpes, FtpTlsMode::Explicit);
    assert_eq!(u_ftpes.scheme(), "ftp");

    // 6. LoopbackPolicy::Deny blocks loopback FTP target fail-closed
    let deny_policy = NetworkPolicyManager::with_components(
        AppConfig::default(),
        Arc::new(NicBindingManager::new("")),
        LoopbackPolicy::Deny,
    );
    let deny_ftp = FtpDownloader::new(deny_policy, disk_pool);
    let mut deny_item = DownloadItem {
        url: format!("ftp://{addr_epsv}/archive/blocked.bin"),
        file_name: "blocked.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let deny_err = deny_ftp
        .download_item(&mut deny_item, CancellationToken::new(), None)
        .await
        .expect_err("LoopbackPolicy::Deny must block loopback FTP");
    assert!(matches!(deny_err, MhsError::SsrfBlocked(_)));
    let _ = payload;
}

// ---------------------------------------------------------------------------
// 3. Queue Scheduler Tests: Aliases, Cron, Quotas, Backoff, PowerAwakeGuard
// ---------------------------------------------------------------------------

#[test]
fn queue_scheduler_aliases_cron_quotas_backoff_and_power_guard() {
    assert_eq!(resolve_canonical_queue_name(""), "Main Download Queue");
    assert_eq!(resolve_canonical_queue_name("Main"), "Main Download Queue");
    assert_eq!(
        resolve_canonical_queue_name("Main Queue"),
        "Main Download Queue"
    );
    assert_eq!(
        resolve_canonical_queue_name("Sync"),
        "Synchronization Queue"
    );
    assert_eq!(
        resolve_canonical_queue_name("Sync Queue"),
        "Synchronization Queue"
    );

    // Exponential retry backoff: min(300s, interval * 2^(min(4, retries-1)))
    assert_eq!(compute_retry_backoff_secs(10, 1), 10);
    assert_eq!(compute_retry_backoff_secs(10, 2), 20);
    assert_eq!(compute_retry_backoff_secs(10, 3), 40);
    assert_eq!(compute_retry_backoff_secs(10, 4), 80);
    assert_eq!(compute_retry_backoff_secs(10, 5), 160);
    assert_eq!(compute_retry_backoff_secs(10, 6), 160);
    assert_eq!(compute_retry_backoff_secs(30, 5), 300);

    // Post-queue command validation rejects newlines/NUL
    assert_eq!(
        validate_post_queue_command("echo ok", None).as_deref(),
        Some("echo ok")
    );
    assert!(validate_post_queue_command("echo hi\r\ncalc.exe", None).is_none());

    // Scheduled HH:mm + active days + one-shot date + wake timer
    let mut cfg = AppConfig {
        queues: AppConfig::default_queues(),
        prevent_system_sleep: true,
        auto_retry_interval_sec: 10,
        quota_enabled: true,
        quota_limit_megabytes: 1, // 1 MiB
        quota_window_hours: 2,
        ..Default::default()
    };

    // Configure Main Download Queue with one-shot scheduled start & stop
    cfg.queues[0].enable_scheduled_start = true;
    cfg.queues[0].start_time_hhmm = "02:30".into();
    cfg.queues[0].enable_scheduled_stop = true;
    cfg.queues[0].stop_time_hhmm = "04:00".into();
    cfg.queues[0].once_at_date_yyyy_mm_dd = "2026-07-15".into();
    cfg.queues[0].active_days_csv = "Mon,Tue,Wed,Thu,Fri".into();
    cfg.queues[0].run_command_when_done = "echo done".into();

    let wed_02_29_naive = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(2026, 7, 15).unwrap(),
        NaiveTime::from_hms_opt(2, 29, 0).unwrap(),
    );
    let wed_02_29: DateTime<Local> = Local.from_local_datetime(&wed_02_29_naive).unwrap();
    let wake = next_scheduled_wake_time(&cfg.queues, wed_02_29).expect("wake time expected");
    assert_eq!(
        wake.format("%Y-%m-%d %H:%M").to_string(),
        "2026-07-15 02:30"
    );

    let mut items = vec![DownloadItem {
        id: "item-1".into(),
        queue_name: "Main".into(),
        status_code: DownloadStatus::Queued.code(),
        ..Default::default()
    }];

    let mut sched = QueueScheduler::new();
    assert!(
        !sched.has_active_power_guard(),
        "idle scheduler must not hold PowerAwakeGuard"
    );

    // Wrong date/time: does not fire
    let t1 = sched.tick_at(
        &mut cfg,
        &mut items,
        wed_02_29,
        wed_02_29.with_timezone(&Utc),
    );
    assert!(t1.items_to_start.is_empty());
    assert!(!sched.is_queue_running("Main Download Queue"));

    // Exact match: 2026-07-15 02:30 -> fires start, adopts Main alias, clears one-shot date
    let wed_02_30_naive = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(2026, 7, 15).unwrap(),
        NaiveTime::from_hms_opt(2, 30, 0).unwrap(),
    );
    let wed_02_30: DateTime<Local> = Local.from_local_datetime(&wed_02_30_naive).unwrap();
    let t2 = sched.tick_at(
        &mut cfg,
        &mut items,
        wed_02_30,
        wed_02_30.with_timezone(&Utc),
    );
    assert!(sched.is_queue_running("Main Download Queue"));
    assert_eq!(t2.items_to_start, vec!["item-1".to_string()]);
    assert!(
        !cfg.queues[0].enable_scheduled_start,
        "one-shot schedule cleared after firing"
    );
    assert!(cfg.queues[0].once_at_date_yyyy_mm_dd.is_empty());

    // PowerAwakeGuard lifecycle: acquire when active transfer runs, release when finished/idle
    sched.mark_item_active("item-1", &cfg);
    assert!(
        sched.has_active_power_guard(),
        "PowerAwakeGuard must be held during active transfer"
    );

    // Rolling hourly bandwidth quota enforcement
    let now_utc = Utc::now();
    record_quota_bytes(&mut cfg, 512 * 1024, now_utc - chrono::Duration::hours(3)); // outside 2h window
    record_quota_bytes(&mut cfg, 600 * 1024, now_utc);
    assert!(!is_quota_exceeded(&cfg, now_utc));
    assert_eq!(current_quota_window_bytes(&cfg, now_utc), 600 * 1024);

    record_quota_bytes(&mut cfg, 500 * 1024, now_utc);
    assert!(
        is_quota_exceeded(&cfg, now_utc),
        "rolling hourly quota should trigger at >= 1 MiB"
    );

    // Tick while quota exceeded should pause active transfer and stop launching queued items
    let t3 = sched.tick_at(&mut cfg, &mut items, wed_02_30, now_utc);
    assert_eq!(t3.items_to_pause, vec!["item-1".to_string()]);
    assert!(!sched.is_queue_running("Main Download Queue"));

    sched.mark_item_finished("item-1", &cfg);
    assert!(
        !sched.has_active_power_guard(),
        "PowerAwakeGuard must be released cleanly when active transfers drop to 0"
    );

    // Retry backoff enforcement on failed item
    items[0].set_status(DownloadStatus::Error, "Error");
    items[0].retry_count = 0;
    let backoff_1 = sched.mark_item_failed(&mut items[0], &cfg, now_utc);
    assert_eq!(backoff_1, 10);
    assert_eq!(items[0].retry_count, 1);
    assert!(sched.next_retry_after("item-1").is_some());

    // When prevent_system_sleep is disabled, guard is released even if active
    sched.mark_item_active("item-2", &cfg);
    assert!(sched.has_active_power_guard());
    cfg.prevent_system_sleep = false;
    sched.sync_power_guard(&cfg);
    assert!(!sched.has_active_power_guard());
    sched.mark_item_finished("item-2", &cfg);

    // Sync Queue periodic sync minimum 5m enforcement + update detection + completion descriptor
    let mut sync_cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    sync_cfg.queues[1].periodic_sync_minutes = 1; // clamped to min 5 min
    let mut sync_items = vec![DownloadItem {
        id: "sync-1".into(),
        url: "https://cdn.example.com/feed.zip".into(),
        queue_name: "Sync".into(),
        etag: "\"v1\"".into(),
        status_code: DownloadStatus::Completed.code(),
        ..Default::default()
    }];
    let mut sync_sched = QueueScheduler::new();
    let t_sync0 = sync_sched.tick_at(&mut sync_cfg, &mut sync_items, wed_02_30, now_utc);
    assert_eq!(
        t_sync0.sync_probes_due,
        vec!["Synchronization Queue".to_string()]
    );
    let t_sync3m = sync_sched.tick_at(
        &mut sync_cfg,
        &mut sync_items,
        wed_02_30,
        now_utc + chrono::Duration::minutes(3),
    );
    assert!(
        t_sync3m.sync_probes_due.is_empty(),
        "min 5 min interval enforced"
    );
    let t_sync5m = sync_sched.tick_at(
        &mut sync_cfg,
        &mut sync_items,
        wed_02_30,
        now_utc + chrono::Duration::minutes(5),
    );
    assert_eq!(
        t_sync5m.sync_probes_due,
        vec!["Synchronization Queue".to_string()]
    );
    assert!(is_remote_sync_update_available(
        "\"v2\"",
        "",
        100,
        &sync_items[0]
    ));
    assert!(!is_remote_sync_update_available(
        "\"v1\"",
        "",
        -1,
        &sync_items[0]
    ));

    // Per-queue byte quota & queue completion descriptor
    let mut q_cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    q_cfg.queues[0].run_command_when_done = "echo queue-finished".into();
    let mut q_items = vec![DownloadItem {
        id: "q-1".into(),
        queue_name: "Main Queue".into(),
        status_code: DownloadStatus::Queued.code(),
        ..Default::default()
    }];
    let mut q_sched = QueueScheduler::new();
    let s_res = q_sched.start_queue("Main", &q_cfg, &mut q_items, now_utc);
    assert_eq!(s_res.items_to_start, vec!["q-1".to_string()]);
    q_sched.mark_item_active("q-1", &q_cfg);
    q_items[0].set_status(DownloadStatus::Completed, "Complete");
    q_sched.mark_item_finished("q-1", &q_cfg);
    let done_tick = q_sched.tick_at(&mut q_cfg, &mut q_items, wed_02_30, now_utc);
    assert_eq!(done_tick.completed_queues.len(), 1);
    assert_eq!(
        done_tick.completed_queues[0]
            .run_command_when_done
            .as_deref(),
        Some("echo queue-finished")
    );

    // Per-queue byte quota (`ShihabQuotaMegabytes`) pauses active items cleanly
    let mut pq_cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    pq_cfg.queues[0].quota_megabytes = 1; // 1 MiB per-queue run limit
    let mut pq_items = vec![DownloadItem {
        id: "pq-1".into(),
        queue_name: "Main Queue".into(),
        status_code: DownloadStatus::Queued.code(),
        downloaded_bytes: 0,
        ..Default::default()
    }];
    let mut pq_sched = QueueScheduler::new();
    let pq_start = pq_sched.start_queue("Main", &pq_cfg, &mut pq_items, now_utc);
    assert_eq!(pq_start.items_to_start, vec!["pq-1".to_string()]);
    pq_sched.mark_item_active("pq-1", &pq_cfg);
    pq_items[0].downloaded_bytes = 1024 * 1024;
    let pq_tick = pq_sched.tick_at(&mut pq_cfg, &mut pq_items, wed_02_30, now_utc);
    assert_eq!(pq_tick.items_to_pause, vec!["pq-1".to_string()]);
    assert!(!pq_sched.is_queue_running("Main Download Queue"));

    // OS Wake timer scheduling for future timestamp (and clean cancel on drop)
    let future_dt = Local::now() + chrono::Duration::minutes(5);
    let mut wake_queues = AppConfig::default_queues();
    wake_queues[0].enable_scheduled_start = true;
    wake_queues[0].start_time_hhmm = future_dt.format("%H:%M").to_string();
    wake_queues[0].once_at_date_yyyy_mm_dd = future_dt.format("%Y-%m-%d").to_string();
    let scheduled = q_sched.sync_wake_timer(&wake_queues, Local::now()).unwrap();
    assert!(scheduled.is_some());
}

// ---------------------------------------------------------------------------
// 4. Post-Processor Tests: DRM, Checksum, Rename, MotW, Timestamp, Zip/Zip-Slip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn post_processor_drm_checksum_rename_motw_timestamp_mux_zip_and_av() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = loopback_policy(AppConfig::default());
    let vault_tmp = tempfile::tempdir().unwrap();
    let test_vault = SecretsVault::with_test_identity(
        "user",
        "HOST",
        vault_tmp.path(),
        vault_tmp.path().join("vault.key"),
    )
    .with_dpapi_disabled();
    let pp = DownloadPostProcessor::new(policy.clone()).with_vault(test_vault);

    // A. DRM rejection deletes assembled file and returns Err(MhsError::DrmProtected)
    let drm_part = tmp.path().join("drm_movie.mp4.mhs.part");
    std::fs::write(&drm_part, build_drm_pssh_mp4()).unwrap();
    let mut drm_item = DownloadItem {
        url: "https://cdn.example.com/drm_movie.mp4".into(),
        file_name: "drm_movie.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut cfg = AppConfig::default();
    let drm_err = pp
        .process(
            &mut drm_item,
            &mut cfg,
            &drm_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("DRM file must be rejected");
    assert!(matches!(drm_err, MhsError::DrmProtected(_)));
    assert!(!drm_part.exists(), "DRM-protected file must be deleted");

    // B. Deferred rename path traversal rejection
    let good_file_src = tmp.path().join("payload.bin.mhs.part");
    std::fs::write(&good_file_src, b"hello world payload").unwrap();
    let mut trav_item = DownloadItem {
        url: "https://cdn.example.com/payload.bin".into(),
        file_name: "payload.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        deferred_rename_target: "..\\..\\evil.exe".into(),
        ..Default::default()
    };
    let trav_err = pp
        .process(
            &mut trav_item,
            &mut cfg,
            &good_file_src,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("traversal in deferred_rename_target must fail closed");
    assert!(matches!(trav_err, MhsError::PathUnsafe(_)));

    // C. Expected checksum mismatch error
    let mut bad_sum_item = DownloadItem {
        url: "https://cdn.example.com/payload.bin".into(),
        file_name: "payload.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        expected_checksum: format!("sha256:{}", "0".repeat(64)),
        ..Default::default()
    };
    let sum_err = pp
        .process(
            &mut bad_sum_item,
            &mut cfg,
            &good_file_src,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("checksum mismatch must fail");
    assert!(matches!(sum_err, MhsError::ChecksumMismatch { .. }));

    // D. Happy-path: deferred rename + SHA-256 checksum + MotW (credentials stripped) + Last-Modified + clean ZIP auto-extract
    let zip_part = tmp.path().join("bundle.zip.mhs.part");
    {
        let f = std::fs::File::create(&zip_part).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.start_file("folder/hello.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"clean zip content").unwrap();
        zw.finish().unwrap();
    }
    let zip_bytes = std::fs::read(&zip_part).unwrap();
    let expected_zip_sha = sha256_hex(&zip_bytes);

    let mut clean_item = DownloadItem {
        url: "https://alice:topsecret@cdn.example.com/bundle.zip".into(),
        referer: "https://user:pass@portal.example.com/dl".into(),
        file_name: "bundle.zip".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        deferred_rename_target: "renamed_bundle.zip".into(),
        expected_checksum: format!("sha256:{expected_zip_sha}"),
        server_last_modified: "Sat, 15 Jun 2024 12:30:45 GMT".into(),
        auto_extract: true,
        ..Default::default()
    };
    let mut zip_cfg = AppConfig {
        write_zone_identifier: true,
        set_server_file_timestamp: true,
        ..Default::default()
    };

    let outcome = pp
        .process(
            &mut clean_item,
            &mut zip_cfg,
            &zip_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect("clean post-process succeeds");

    assert_eq!(
        outcome.final_path.file_name().and_then(|s| s.to_str()),
        Some("renamed_bundle.zip")
    );
    assert_eq!(outcome.sha256_hex, expected_zip_sha);
    assert!(clean_item.deferred_rename_target.is_empty());

    // MotW ADS written with credentials stripped
    let ads_content =
        std::fs::read_to_string(format!("{}:Zone.Identifier", outcome.final_path.display()))
            .expect("Zone.Identifier ADS written");
    assert!(ads_content.contains("ZoneId=3"));
    assert!(ads_content.contains("HostUrl=https://cdn.example.com/bundle.zip"));
    assert!(!ads_content.contains("topsecret"));
    assert!(!ads_content.contains("pass"));

    // Last-Modified timestamp applied
    let modified: DateTime<Utc> = std::fs::metadata(&outcome.final_path)
        .unwrap()
        .modified()
        .unwrap()
        .into();
    assert_eq!(
        modified.format("%Y-%m-%d %H:%M:%S").to_string(),
        "2024-06-15 12:30:45"
    );

    // Clean ZIP extracted
    let extract_res = outcome.extract_result.expect("clean zip extracted");
    assert_eq!(extract_res.extracted_files, 1);
    assert_eq!(
        std::fs::read(tmp.path().join("folder").join("hello.txt")).unwrap(),
        b"clean zip content"
    );

    // E. Zip-Slip rejection in post-processor
    let evil_zip = tmp.path().join("evil.zip.mhs.part");
    {
        let f = std::fs::File::create(&evil_zip).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.start_file("../escape.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"pwned").unwrap();
        zw.finish().unwrap();
    }
    let mut evil_item = DownloadItem {
        url: "https://cdn.example.com/evil.zip".into(),
        file_name: "evil.zip".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auto_extract: true,
        ..Default::default()
    };
    let slip_err = pp
        .process(
            &mut evil_item,
            &mut zip_cfg,
            &evil_zip,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("Zip-Slip must be rejected");
    assert!(
        matches!(
            slip_err,
            MhsError::PathUnsafe(_) | MhsError::ArchiveUnsafe(_)
        ),
        "expected PathUnsafe or ArchiveUnsafe on Zip-Slip, got {slip_err:?}"
    );
    assert!(!tmp.path().parent().unwrap().join("escape.txt").exists());

    // F. Companion audio download + lossless mux_media_auto in post-processor
    let audio_mp4 = Arc::new(build_progressive_single_track_mp4(false, &[0xBB; 256]));
    let audio_srv_addr = start_axum_server(Router::new().route(
        "/audio.m4a",
        get(move || {
            let d = audio_mp4.clone();
            async move { d.as_ref().clone() }
        }),
    ))
    .await;

    let video_only_part = tmp.path().join("video_only.mp4.mhs.part");
    std::fs::write(
        &video_only_part,
        build_progressive_single_track_mp4(true, &[0xAA; 512]),
    )
    .unwrap();

    let mut mux_item = DownloadItem {
        url: format!("http://{audio_srv_addr}/video_only.mp4"),
        file_name: "video_only.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        audio_companion_url: format!("http://{audio_srv_addr}/audio.m4a"),
        ..Default::default()
    };
    let mux_outcome = pp
        .process(
            &mut mux_item,
            &mut cfg,
            &video_only_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect("companion audio mux succeeds");
    assert!(mux_outcome.mux_outcome.is_some());
    let muxed_probe = inspect_media_file(&mux_outcome.final_path).unwrap();
    assert_eq!(muxed_probe.container, ContainerKind::Mp4);
    assert!(muxed_probe.has_video && muxed_probe.has_audio);
    assert!(
        !video_only_part.exists(),
        "intermediate primary part must be deleted after successful Stage 4 companion mux"
    );

    // G. Antivirus CLI scanner validation: reject UNC/relative paths, run rooted .exe inside ScopedJobObject
    let scan_target = tmp.path().join("scan_me.bin.mhs.part");
    std::fs::write(&scan_target, b"scan bytes").unwrap();
    let mut scan_item = DownloadItem {
        url: "https://cdn.example.com/scan_me.bin".into(),
        file_name: "scan_me.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut bad_av_cfg = AppConfig {
        enable_virus_check: true,
        virus_scanner_exe: r"\\evilserver\share\scanner.exe".into(),
        ..Default::default()
    };
    let av_err = pp
        .process(
            &mut scan_item,
            &mut bad_av_cfg,
            &scan_target,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("UNC virus scanner path must be rejected fail-closed");
    assert!(matches!(av_err, MhsError::PathUnsafe(_)));

    let cmd_exe = std::env::var_os("SystemRoot")
        .map(|r| std::path::PathBuf::from(r).join("System32").join("cmd.exe"))
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows\System32\cmd.exe"));
    if cmd_exe.exists() {
        let mut ok_av_cfg = AppConfig {
            enable_virus_check: true,
            virus_scanner_exe: cmd_exe.to_string_lossy().into_owned(),
            virus_scanner_args: "/C exit 0".into(),
            ..Default::default()
        };
        let scan_final = tmp.path().join("scan_me.bin");
        let av_ok = pp
            .process(
                &mut scan_item,
                &mut ok_av_cfg,
                &scan_final,
                &[],
                CancellationToken::new(),
                None,
            )
            .await
            .expect("valid rooted AV scanner inside ScopedJobObject succeeds");
        assert!(av_ok.virus_scan_ran);
        assert_eq!(av_ok.virus_scan_exit_code, Some(0));
    }

    // H. Split-archive deferral when sibling volume is still active
    let split_part = tmp.path().join("archive.zip.001");
    std::fs::write(&split_part, b"PK\x03\x04splitpart").unwrap();
    let mut split_item = DownloadItem {
        url: "https://cdn.example.com/archive.zip.001".into(),
        file_name: "archive.zip.001".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auto_extract: true,
        ..Default::default()
    };
    let active_sibling = vec![tmp.path().join("archive.zip.002")];
    let split_out = pp
        .process(
            &mut split_item,
            &mut zip_cfg,
            &split_part,
            &active_sibling,
            CancellationToken::new(),
            None,
        )
        .await
        .expect("split volume defers cleanly without error");
    assert!(split_out.deferred_split_archive);
    assert!(split_out.extract_result.is_none());
}

// ---------------------------------------------------------------------------
// 5. Round 1 Review Regressions: FTP, Overnight Scheduler, AV & PostProcessor
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ftp_round1_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let disk_pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let ftp = FtpDownloader::new(loopback_policy(AppConfig::default()), disk_pool);

    // 1. Oversized FTP reply (> 8 KiB without '\n') rejected fail-closed without OOM
    let oversized_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oversized_addr = oversized_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = oversized_listener.accept().await {
            let chunk = vec![b'A'; 16 * 1024];
            let _ = s.write_all(&chunk).await;
            let _ = s.shutdown().await;
        }
    });
    let oversized_err = ftp
        .probe_url(
            &format!("ftp://{oversized_addr}/file.bin"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized FTP reply > 8 KiB must fail closed");
    assert!(
        matches!(oversized_err, MhsError::Io(_)),
        "expected Io(InvalidData), got {oversized_err:?}"
    );

    // 2. Malformed UTF-8 byte boundary single-line FTP reply ("220é\r\n") rejected cleanly (no panic)
    let bad_utf8_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_utf8_addr = bad_utf8_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = bad_utf8_listener.accept().await {
            let _ = s.write_all("220\u{00e9}\r\n".as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    let bad_utf8_err = ftp
        .probe_url(
            &format!("ftp://{bad_utf8_addr}/file.bin"),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("malformed FTP single-line reply must be rejected without panic");
    assert!(
        matches!(bad_utf8_err, MhsError::Io(_)),
        "expected Io(InvalidData), got {bad_utf8_err:?}"
    );

    // 3. Multi-segment FTP resume with deleted/truncated .mhs.part resets cleanly (no zero-fill corruption)
    let payload_len = 600 * 1024usize;
    let payload: Arc<Vec<u8>> = Arc::new(
        (0..payload_len)
            .map(|i| ((i.wrapping_mul(53) ^ (i >> 3)) & 0xFF) as u8)
            .collect(),
    );
    let expected_sha = sha256_hex(&payload);
    let (addr_resume, _) = start_mock_ftp_server(payload.clone(), false, None).await;
    let mut resume_item = DownloadItem {
        url: format!("ftp://{addr_resume}/resume.bin"),
        file_name: "resume_missing_part.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        total_bytes: payload_len as i64,
        max_connections: 2,
        // Deliberately claim half of each segment was already written, while .mhs.part does NOT exist on disk!
        segments: vec![
            SegmentChunk {
                segment_index: 1,
                start_byte: 0,
                end_byte: 303_103,
                downloaded_bytes: 150_000,
                ..Default::default()
            },
            SegmentChunk {
                segment_index: 2,
                start_byte: 303_104,
                end_byte: (payload_len - 1) as i64,
                downloaded_bytes: 150_000,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let resume_out = ftp
        .download_item(&mut resume_item, CancellationToken::new(), None)
        .await
        .expect("missing .mhs.part should reset segments and complete cleanly");
    assert_eq!(
        std::fs::read(&resume_out.target_path).unwrap(),
        *payload,
        "deleted .mhs.part must not produce zero-filled bytes on resume"
    );
    assert_eq!(resume_out.sha256_hex, expected_sha);

    // 3b. Truncated .mhs.part smaller than claimed resume bytes also resets cleanly
    let trunc_part_path = tmp.path().join("resume_trunc.bin.mhs.part");
    std::fs::write(&trunc_part_path, [0x11u8; 1024]).unwrap();
    let mut trunc_item = DownloadItem {
        url: format!("ftp://{addr_resume}/resume.bin"),
        file_name: "resume_trunc.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        total_bytes: payload_len as i64,
        max_connections: 2,
        segments: vec![
            SegmentChunk {
                segment_index: 1,
                start_byte: 0,
                end_byte: 303_103,
                downloaded_bytes: 50_000,
                ..Default::default()
            },
            SegmentChunk {
                segment_index: 2,
                start_byte: 303_104,
                end_byte: (payload_len - 1) as i64,
                downloaded_bytes: 50_000,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let trunc_out = ftp
        .download_item(&mut trunc_item, CancellationToken::new(), None)
        .await
        .expect("truncated .mhs.part should reset segments and complete cleanly");
    assert_eq!(
        std::fs::read(&trunc_out.target_path).unwrap(),
        *payload,
        "truncated .mhs.part must not leave stale/zero-filled bytes on resume"
    );

    // 4. Single-segment unknown-size RETR ending with 426 abort MUST fail closed (never promote truncated file)
    let abort_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let abort_addr = abort_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((ctrl, _)) = abort_listener.accept().await {
            let (r, mut w) = ctrl.into_split();
            let mut reader = BufReader::new(r);
            let _ = w.write_all(b"220 Mock Abort FTP\r\n").await;
            let mut line = String::new();
            let mut dl_opt: Option<TcpListener> = None;
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let cmd = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                match cmd.as_str() {
                    "USER" => {
                        let _ = w.write_all(b"331 OK\r\n").await;
                    }
                    "PASS" => {
                        let _ = w.write_all(b"230 OK\r\n").await;
                    }
                    "TYPE" => {
                        let _ = w.write_all(b"200 OK\r\n").await;
                    }
                    "SIZE" => {
                        let _ = w.write_all(b"502 Unknown size\r\n").await;
                    }
                    "MDTM" => {
                        let _ = w.write_all(b"502 No MDTM\r\n").await;
                    }
                    "EPSV" => {
                        let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let p = dl.local_addr().unwrap().port();
                        dl_opt = Some(dl);
                        let _ = w
                            .write_all(
                                format!("229 Extended Passive Mode (|||{p}|)\r\n").as_bytes(),
                            )
                            .await;
                    }
                    "RETR" => {
                        let _ = w.write_all(b"150 Opening data\r\n").await;
                        if let Some(dl) = dl_opt.take()
                            && let Ok((mut ds, _)) = dl.accept().await
                        {
                            let _ = ds.write_all(b"partial truncated body").await;
                            let _ = ds.shutdown().await;
                        }
                        let _ = w
                            .write_all(b"426 Connection closed; transfer aborted.\r\n")
                            .await;
                    }
                    "QUIT" => {
                        let _ = w.write_all(b"221 Bye\r\n").await;
                        break;
                    }
                    _ => {
                        let _ = w.write_all(b"500 Unknown\r\n").await;
                    }
                }
            }
        }
    });
    let mut abort_item = DownloadItem {
        url: format!("ftp://{abort_addr}/truncated.bin"),
        file_name: "truncated.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        max_connections: 1,
        ..Default::default()
    };
    let abort_err = ftp
        .download_item(&mut abort_item, CancellationToken::new(), None)
        .await
        .expect_err("FTP 426 after data close must fail closed");
    assert!(matches!(abort_err, MhsError::Io(_)));
    assert!(
        !tmp.path().join("truncated.bin").exists(),
        "aborted unknown-size FTP file must not be moved to final target"
    );
}

#[test]
fn scheduler_round1_regressions() {
    // 1. Overnight schedule (23:00 -> 02:00, Mon..Fri) stops cleanly on Saturday 02:00,
    //    and unpadded "2:30" matches 02:30.
    let mut cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    cfg.queues[0].enable_scheduled_start = true;
    cfg.queues[0].start_time_hhmm = "23:00".into();
    cfg.queues[0].enable_scheduled_stop = true;
    cfg.queues[0].stop_time_hhmm = "2:00".into(); // single-digit hour!
    cfg.queues[0].active_days_csv = "Mon,Tue,Wed,Thu,Fri".into();

    let mut items = vec![DownloadItem {
        id: "night-1".into(),
        queue_name: "Main".into(),
        status_code: DownloadStatus::Queued.code(),
        ..Default::default()
    }];
    let mut sched = QueueScheduler::new();

    // Friday 2026-07-17 23:00 -> starts queue
    let fri_2300_naive = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(2026, 7, 17).unwrap(),
        NaiveTime::from_hms_opt(23, 0, 0).unwrap(),
    );
    let fri_2300: DateTime<Local> = Local.from_local_datetime(&fri_2300_naive).unwrap();
    let t_start = sched.tick_at(&mut cfg, &mut items, fri_2300, fri_2300.with_timezone(&Utc));
    assert_eq!(t_start.items_to_start, vec!["night-1".to_string()]);
    assert!(sched.is_queue_running("Main Download Queue"));
    sched.mark_item_active("night-1", &cfg);

    // Saturday 2026-07-18 02:00 (Sat is NOT in active_days_csv, Fri was yesterday!) -> stops queue!
    let sat_0200_naive = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(2026, 7, 18).unwrap(),
        NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
    );
    let sat_0200: DateTime<Local> = Local.from_local_datetime(&sat_0200_naive).unwrap();
    let t_stop = sched.tick_at(&mut cfg, &mut items, sat_0200, sat_0200.with_timezone(&Utc));
    assert_eq!(
        t_stop.items_to_pause,
        vec!["night-1".to_string()],
        "overnight stop must trigger on Saturday 02:00 based on Friday start weekday"
    );
    assert!(!sched.is_queue_running("Main Download Queue"));
    sched.mark_item_finished("night-1", &cfg);

    // Unpadded start_time "2:30" matches 02:30 in wake calculator and tick_at, and multi-day dedupe works
    cfg.queues[0].start_time_hhmm = "2:30".into();
    cfg.queues[0].stop_time_hhmm = "04:00".into();
    let tue_0229 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 14).unwrap(),
            NaiveTime::from_hms_opt(2, 29, 0).unwrap(),
        ))
        .unwrap();
    let wake = next_scheduled_wake_time(&cfg.queues, tue_0229).expect("wake expected for 2:30");
    assert_eq!(
        wake.format("%Y-%m-%d %H:%M").to_string(),
        "2026-07-14 02:30"
    );

    let tue_0230 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 14).unwrap(),
            NaiveTime::from_hms_opt(2, 30, 0).unwrap(),
        ))
        .unwrap();
    let wed_0230 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 15).unwrap(),
            NaiveTime::from_hms_opt(2, 30, 0).unwrap(),
        ))
        .unwrap();
    let t_tue = sched.tick_at(&mut cfg, &mut items, tue_0230, tue_0230.with_timezone(&Utc));
    assert_eq!(t_tue.items_to_start, vec!["night-1".to_string()]);
    sched.stop_queue("Main", &items);
    // Same HH:MM on the NEXT day MUST still fire because dedupe key includes yyyy-MM-dd
    let t_wed = sched.tick_at(&mut cfg, &mut items, wed_0230, wed_0230.with_timezone(&Utc));
    assert_eq!(t_wed.items_to_start, vec!["night-1".to_string()]);

    // 2. One-shot date with BOTH enable_scheduled_start and enable_scheduled_stop preserves stop!
    let mut once_cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    once_cfg.queues[0].enable_scheduled_start = true;
    once_cfg.queues[0].start_time_hhmm = "02:30".into();
    once_cfg.queues[0].enable_scheduled_stop = true;
    once_cfg.queues[0].stop_time_hhmm = "04:00".into();
    once_cfg.queues[0].once_at_date_yyyy_mm_dd = "2026-07-20".into();
    once_cfg.queues[0].active_days_csv.clear();

    let mut once_items = vec![DownloadItem {
        id: "once-1".into(),
        queue_name: "Main".into(),
        status_code: DownloadStatus::Queued.code(),
        ..Default::default()
    }];
    let mut once_sched = QueueScheduler::new();
    let mon_0230 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 20).unwrap(),
            NaiveTime::from_hms_opt(2, 30, 0).unwrap(),
        ))
        .unwrap();
    let mon_0400 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 20).unwrap(),
            NaiveTime::from_hms_opt(4, 0, 0).unwrap(),
        ))
        .unwrap();

    let s1 = once_sched.tick_at(
        &mut once_cfg,
        &mut once_items,
        mon_0230,
        mon_0230.with_timezone(&Utc),
    );
    assert_eq!(s1.items_to_start, vec!["once-1".to_string()]);
    assert!(!once_cfg.queues[0].enable_scheduled_start);
    assert!(once_cfg.queues[0].once_at_date_yyyy_mm_dd.is_empty());
    once_sched.mark_item_active("once-1", &once_cfg);

    let s2 = once_sched.tick_at(
        &mut once_cfg,
        &mut once_items,
        mon_0400,
        mon_0400.with_timezone(&Utc),
    );
    assert_eq!(
        s2.items_to_pause,
        vec!["once-1".to_string()],
        "one-shot scheduled stop must still fire after one-shot start cleared once_at_date"
    );
    assert!(!once_sched.is_queue_running("Main Download Queue"));

    // 3. One-shot OVERNIGHT date (2026-07-24 23:00 -> 2026-07-25 02:00) preserves stop onto next calendar day!
    let mut once_night_cfg = AppConfig {
        queues: AppConfig::default_queues(),
        ..Default::default()
    };
    once_night_cfg.queues[0].enable_scheduled_start = true;
    once_night_cfg.queues[0].start_time_hhmm = "23:00".into();
    once_night_cfg.queues[0].enable_scheduled_stop = true;
    once_night_cfg.queues[0].stop_time_hhmm = "2:00".into();
    once_night_cfg.queues[0].once_at_date_yyyy_mm_dd = "2026-07-24".into();
    once_night_cfg.queues[0].active_days_csv.clear();

    let mut once_night_items = vec![DownloadItem {
        id: "once-night-1".into(),
        queue_name: "Main".into(),
        status_code: DownloadStatus::Queued.code(),
        ..Default::default()
    }];
    let mut once_night_sched = QueueScheduler::new();
    let jul24_2300 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 24).unwrap(),
            NaiveTime::from_hms_opt(23, 0, 0).unwrap(),
        ))
        .unwrap();
    let jul25_0200 = Local
        .from_local_datetime(&NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 7, 25).unwrap(),
            NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        ))
        .unwrap();
    let on1 = once_night_sched.tick_at(
        &mut once_night_cfg,
        &mut once_night_items,
        jul24_2300,
        jul24_2300.with_timezone(&Utc),
    );
    assert_eq!(on1.items_to_start, vec!["once-night-1".to_string()]);
    once_night_sched.mark_item_active("once-night-1", &once_night_cfg);
    let on2 = once_night_sched.tick_at(
        &mut once_night_cfg,
        &mut once_night_items,
        jul25_0200,
        jul25_0200.with_timezone(&Utc),
    );
    assert_eq!(on2.items_to_pause, vec!["once-night-1".to_string()]);
    assert!(!once_night_sched.is_queue_running("Main Download Queue"));
}

#[tokio::test]
async fn post_processor_round1_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let pp = DownloadPostProcessor::new(loopback_policy(AppConfig::default()));

    let cmd_exe = std::env::var_os("SystemRoot")
        .map(|r| std::path::PathBuf::from(r).join("System32").join("cmd.exe"))
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows\System32\cmd.exe"));

    if cmd_exe.exists() {
        // 1. AV scan runs BEFORE Stage 9 extraction + deletion, AND > 16 KiB stdout/stderr finishes fast without deadlock
        let av_script = tmp.path().join("mock_av.cmd");
        std::fs::write(
            &av_script,
            concat!(
                "@echo off\r\n",
                "if not exist \"%~1\" exit /b 9\r\n",
                "for /L %%i in (1,1,400) do (\r\n",
                "  echo AV_STDOUT_0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF\r\n",
                "  echo AV_STDERR_0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF 1>&2\r\n",
                ")\r\n",
                "exit /b 0\r\n",
            ),
        )
        .unwrap();

        let av_zip_part = tmp.path().join("scanned.zip.mhs.part");
        {
            let f = std::fs::File::create(&av_zip_part).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("inside.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"clean zip data").unwrap();
            zw.finish().unwrap();
        }
        let mut av_zip_item = DownloadItem {
            url: "https://cdn.example.com/scanned.zip".into(),
            file_name: "scanned.zip".into(),
            save_directory: tmp.path().to_string_lossy().into_owned(),
            auto_extract: true,
            ..Default::default()
        };
        let mut av_zip_cfg = AppConfig {
            enable_virus_check: true,
            virus_scanner_exe: cmd_exe.to_string_lossy().into_owned(),
            virus_scanner_args: format!("/C call \"{}\" \"%1\"", av_script.display()),
            delete_archive_after_extract: true,
            ..Default::default()
        };

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pp.process(
                &mut av_zip_item,
                &mut av_zip_cfg,
                &av_zip_part,
                &[],
                CancellationToken::new(),
                None,
            ),
        )
        .await
        .expect("AV scanner writing >16 KiB stdout/stderr must NOT deadlock pipe")
        .expect("AV scan BEFORE delete_archive_after_extract must succeed");

        assert!(res.virus_scan_ran);
        assert_eq!(res.virus_scan_exit_code, Some(0));
        assert!(res.extract_result.is_some());
        assert_eq!(av_zip_item.status(), DownloadStatus::Completed);
        assert!(!tmp.path().join("scanned.zip").exists());
        assert_eq!(
            std::fs::read(tmp.path().join("inside.txt")).unwrap(),
            b"clean zip data"
        );
    }

    // 2. Failing Zip-Slip / Checksum / AV scan MUST set DownloadStatus::Error (never Completed/Rebuilding)
    let slip_part = tmp.path().join("slip_status.zip.mhs.part");
    {
        let f = std::fs::File::create(&slip_part).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.start_file("../escape_status.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"bad").unwrap();
        zw.finish().unwrap();
    }
    let mut slip_item = DownloadItem {
        url: "https://cdn.example.com/slip_status.zip".into(),
        file_name: "slip_status.zip".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        auto_extract: true,
        ..Default::default()
    };
    let mut plain_cfg = AppConfig::default();
    let err = pp
        .process(
            &mut slip_item,
            &mut plain_cfg,
            &slip_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("Zip-Slip must fail");
    assert!(matches!(
        err,
        MhsError::PathUnsafe(_) | MhsError::ArchiveUnsafe(_)
    ));
    assert_eq!(
        slip_item.status(),
        DownloadStatus::Error,
        "failed post-process must set DownloadStatus::Error, got {:?}",
        slip_item.status()
    );

    // Non-archive AV failure (e.g. UNC path) after Stage 5b checksum also leaves DownloadStatus::Error (not Completed)
    let av_fail_part = tmp.path().join("av_fail.bin.mhs.part");
    std::fs::write(&av_fail_part, b"binary data").unwrap();
    let mut av_fail_item = DownloadItem {
        url: "https://cdn.example.com/av_fail.bin".into(),
        file_name: "av_fail.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let mut unc_av_cfg = AppConfig {
        enable_virus_check: true,
        virus_scanner_exe: r"\\evil\share\av.exe".into(),
        ..Default::default()
    };
    let _ = pp
        .process(
            &mut av_fail_item,
            &mut unc_av_cfg,
            &av_fail_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("UNC AV scanner must fail");
    assert_eq!(
        av_fail_item.status(),
        DownloadStatus::Error,
        "failed AV stage must leave DownloadStatus::Error, not Completed"
    );

    // Checksum mismatch also leaves DownloadStatus::Error (not Completed/Rebuilding)
    let bad_sum_part = tmp.path().join("bad_sum_status.bin.mhs.part");
    std::fs::write(&bad_sum_part, b"mismatch data").unwrap();
    let mut bad_sum_item = DownloadItem {
        url: "https://cdn.example.com/bad_sum_status.bin".into(),
        file_name: "bad_sum_status.bin".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        expected_checksum: format!("sha256:{}", "f".repeat(64)),
        ..Default::default()
    };
    let sum_err = pp
        .process(
            &mut bad_sum_item,
            &mut plain_cfg,
            &bad_sum_part,
            &[],
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("checksum mismatch must fail");
    assert!(matches!(sum_err, MhsError::ChecksumMismatch { .. }));
    assert_eq!(bad_sum_item.status(), DownloadStatus::Error);
}

fn parse_range_header_bounds(headers: &HeaderMap, total: usize) -> Option<(usize, usize)> {
    let raw = headers.get(header::RANGE)?.to_str().ok()?;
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
    (end >= start).then_some((start, end))
}

#[tokio::test]
async fn companion_audio_parallel_ranges_telemetry_staging_and_cancel_cleanup() {
    let video_mp4 = Arc::new(build_progressive_single_track_mp4(
        true,
        &vec![0xAA; 530_000],
    ));
    let audio_mp4 = Arc::new(build_progressive_single_track_mp4(
        false,
        &vec![0xBB; 300_000],
    ));
    assert!(video_mp4.len() >= 524_288);
    assert!(audio_mp4.len() > 262_144);

    let audio_range_hits = Arc::new(AtomicUsize::new(0));
    let slow_started = Arc::new(tokio::sync::Notify::new());

    let v_clone = video_mp4.clone();
    let a_clone = audio_mp4.clone();
    let a_hits = audio_range_hits.clone();
    let slow_notify = slow_started.clone();

    let router = Router::new()
        .route(
            "/video.mp4",
            any(move |req: Request<Body>| {
                let data = v_clone.clone();
                async move {
                    let total = data.len();
                    if let Some((start, end)) = parse_range_header_bounds(req.headers(), total) {
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(header::CONTENT_LENGTH, end - start + 1)
                            .body(Body::from(data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, total)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/audio.m4a",
            any(move |req: Request<Body>| {
                let data = a_clone.clone();
                let hits = a_hits.clone();
                async move {
                    let total = data.len();
                    if let Some((start, end)) = parse_range_header_bounds(req.headers(), total) {
                        if end.saturating_sub(start) > 0 {
                            hits.fetch_add(1, Ordering::Relaxed);
                        }
                        Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(header::CONTENT_LENGTH, end - start + 1)
                            .body(Body::from(data[start..=end].to_vec()))
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(header::CONTENT_LENGTH, total)
                            .body(Body::from(data.as_ref().clone()))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/slow_audio.m4a",
            any(move |req: Request<Body>| {
                let notify = slow_notify.clone();
                let audio_len = audio_mp4.len();
                async move {
                    if let Some((start, end)) = parse_range_header_bounds(req.headers(), audio_len)
                    {
                        if start == 0 && end == 0 {
                            return Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::ACCEPT_RANGES, "bytes")
                                .header(header::CONTENT_RANGE, format!("bytes 0-0/{audio_len}"))
                                .header(header::CONTENT_LENGTH, 1)
                                .body(Body::from(vec![0u8]))
                                .unwrap();
                        }
                        notify.notify_one();
                        let s = stream::pending::<Result<Bytes, std::io::Error>>();
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{audio_len}"),
                            )
                            .header(header::CONTENT_LENGTH, end - start + 1)
                            .body(Body::from_stream(s))
                            .unwrap();
                    }
                    notify.notify_one();
                    let s = stream::pending::<Result<Bytes, std::io::Error>>();
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(
                            header::CONTENT_RANGE,
                            format!("bytes 0-{}/{audio_len}", audio_len - 1),
                        )
                        .header(header::CONTENT_LENGTH, audio_len)
                        .body(Body::from_stream(s))
                        .unwrap()
                }
            }),
        );

    let addr = start_axum_server(router).await;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = AppConfig::default();
    let policy = loopback_policy(cfg.clone());
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(policy.clone(), pool.clone(), relay);
    let pp = DownloadPostProcessor::new(policy).with_disk_pool(pool);

    // 1. Primary video transfer with audio_companion_url must stay at .mhs.part and emit telemetry
    let stage1_events = Arc::new(Mutex::new(Vec::<TransferProgress>::new()));
    let s1_clone = stage1_events.clone();
    let pcb1: mhs_engine::ProgressCallback = Arc::new(move |p| {
        s1_clone.lock().unwrap().push(p);
    });

    let mut item = DownloadItem {
        url: format!("http://{addr}/video.mp4"),
        file_name: "yt_1080p.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        audio_companion_url: format!("http://{addr}/audio.m4a"),
        max_connections: 4,
        ..Default::default()
    };

    let outcome = engine
        .download_item(&mut item, CancellationToken::new(), Some(pcb1))
        .await
        .expect("primary video stage completes to .mhs.part");

    assert!(
        outcome.target_path.to_string_lossy().ends_with(".mhs.part"),
        "primary download with companion audio must not promote video-only .mhs.part early: {}",
        outcome.target_path.display()
    );
    assert!(
        !tmp.path().join("yt_1080p.mp4").exists(),
        "final .mp4 must not exist before Stage 4 mux completes"
    );
    assert!(
        outcome.sha256_hex.is_empty(),
        "SHA-256 on video-only .mhs.part must be skipped when companion audio mux follows"
    );

    let s1 = stage1_events.lock().unwrap().clone();
    assert!(
        s1.iter().any(|p| p.status == DownloadStatus::Downloading
            && p.status_text == "Downloading"
            && p.resume_supported == Some(true)
            && p.segments
                .as_ref()
                .is_some_and(|segs| !segs.is_empty() && segs[0].segment_index == 1)),
        "expected Downloading telemetry with 1-based segments and Downloading label"
    );
    assert!(
        s1.iter().all(|p| !p.status_text.trim_end().ends_with('%')),
        "raw percentage strings must not be emitted as status_text"
    );
    let last_s1 = s1.last().expect("final exit tick emitted");
    assert_eq!(last_s1.status, DownloadStatus::Rebuilding);
    assert_eq!(last_s1.status_text, "Finalizing...");
    assert_eq!(last_s1.speed_bps, 0.0);
    assert_eq!(last_s1.active_workers, 0);
    assert_eq!(last_s1.downloaded_bytes, outcome.total_bytes);

    // 2. Stage 4 post-processor runs parallel ranged companion audio, emits Rebuilding ticks preserving byte totals, and muxes
    let stage4_events = Arc::new(Mutex::new(Vec::<TransferProgress>::new()));
    let s4_clone = stage4_events.clone();
    let pcb4: mhs_engine::ProgressCallback = Arc::new(move |p| {
        s4_clone.lock().unwrap().push(p);
    });
    let mut cfg_mut = cfg.clone();
    let post = pp
        .process(
            &mut item,
            &mut cfg_mut,
            &outcome.target_path,
            &[],
            CancellationToken::new(),
            Some(pcb4),
        )
        .await
        .expect("Stage 4 parallel companion audio + mux succeeds");

    assert!(
        audio_range_hits.load(Ordering::Relaxed) >= 2,
        "companion audio (>256 KiB) must use multiple ranged slice requests"
    );
    assert!(post.mux_outcome.is_some());
    assert!(post.final_path.exists());
    let muxed = inspect_media_file(&post.final_path).unwrap();
    assert!(muxed.has_video && muxed.has_audio);
    assert!(!outcome.target_path.exists(), ".mhs.part deleted after mux");

    let s4 = stage4_events.lock().unwrap().clone();
    assert!(
        s4.iter()
            .all(|p| p.preserve_byte_totals && p.status == DownloadStatus::Rebuilding)
    );
    assert!(
        s4.iter()
            .any(|p| p.status_text.starts_with("Downloading audio"))
    );
    assert!(
        s4.iter()
            .any(|p| p.status_text == "Merging video + audio...")
    );
    assert!(s4.iter().any(|p| p.status_text == "Verifying checksum..."));

    let leftover_mux_dirs: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".mhs-mux-"))
        .collect();
    assert!(
        leftover_mux_dirs.is_empty(),
        "leftover .mhs-mux-* temp dirs found"
    );

    // 3. Cancellation mid-companion-audio cleans up .mhs-mux-* and companion_audio_raw.part
    let video_part_cancel = tmp.path().join("cancel_vid.mp4.mhs.part");
    std::fs::write(&video_part_cancel, video_mp4.as_ref()).unwrap();
    let mut cancel_item = DownloadItem {
        url: format!("http://{addr}/video.mp4"),
        file_name: "cancel_vid.mp4".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        audio_companion_url: format!("http://{addr}/slow_audio.m4a"),
        max_connections: 4,
        ..Default::default()
    };
    let cancel_tok = CancellationToken::new();
    let killer_tok = cancel_tok.clone();
    let killer = tokio::spawn(async move {
        slow_started.notified().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        killer_tok.cancel();
    });

    let mut cfg_cancel = cfg;
    let cancel_err = pp
        .process(
            &mut cancel_item,
            &mut cfg_cancel,
            &video_part_cancel,
            &[],
            cancel_tok,
            None,
        )
        .await
        .expect_err("mid-companion-audio cancellation must return Cancelled");
    killer.await.unwrap();
    assert!(
        matches!(cancel_err, MhsError::Cancelled),
        "got {cancel_err:?}"
    );

    let mux_dirs_after_cancel: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".mhs-mux-"))
        .collect();
    assert!(
        mux_dirs_after_cancel.is_empty(),
        "RAII guard must delete .mhs-mux-* on companion audio cancellation"
    );
    assert!(
        !tmp.path().join("cancel_vid.mp4").exists(),
        "cancelled companion audio must never promote video-only .mp4"
    );
}

#[test]
fn hls_subresource_safety_enforces_private_lan_boundaries_under_allow_routable_lan() {
    let lan_cfg = AppConfig {
        allow_private_network_downloads: true,
        ..Default::default()
    };
    let lan_policy = NetworkPolicyManager::with_components_and_private_policy(
        lan_cfg,
        Arc::new(NicBindingManager::new("")),
        LoopbackPolicy::Deny,
        PrivateNetworkPolicy::AllowRoutableLan,
    );

    let private_base = url::Url::parse("http://172.16.172.166/live/master.m3u8").unwrap();
    let dflix_base = url::Url::parse("http://dflix.live/live/master.m3u8").unwrap();
    let public_base = url::Url::parse("https://cdn.public.example/live/master.m3u8").unwrap();

    // 1. Private base -> private segment is ALLOWED under AllowRoutableLan
    for allowed_seg in [
        "http://172.16.172.166/live/seg0.ts",
        "http://10.16.100.244/seg1.ts",
        "http://nas.local/seg2.ts",
    ] {
        let cand = url::Url::parse(allowed_seg).unwrap();
        is_safe_hls_subresource_uri(&lan_policy, &private_base, &cand, true).unwrap_or_else(|e| {
            panic!("expected private->private segment {allowed_seg} allowed, got {e:?}")
        });
    }
    let dflix_seg = url::Url::parse("http://172.16.172.166/live/seg0.ts").unwrap();
    is_safe_hls_subresource_uri(&lan_policy, &dflix_base, &dflix_seg, true)
        .expect("resolved private-LAN domain base should allow private segment");

    // 2. Public base -> private segment is BLOCKED with SsrfBlocked
    for blocked_private in [
        "http://172.16.172.166/seg0.ts",
        "http://192.168.1.50/seg0.ts",
        "http://100.64.10.5/seg0.ts",
        "http://nas.local/seg0.ts",
    ] {
        let cand = url::Url::parse(blocked_private).unwrap();
        let err = is_safe_hls_subresource_uri(&lan_policy, &public_base, &cand, false)
            .expect_err("public HLS playlist must not pivot to private LAN segment");
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for public->{blocked_private}, got {err:?}"
        );
    }

    // 3. Private base -> cloud metadata / loopback / Alibaba IMDS is ALWAYS BLOCKED
    for always_blocked in [
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1/admin",
        "http://100.100.100.200/latest/meta-data/",
        "http://metadata.google.internal/computeMetadata/v1/",
    ] {
        let cand = url::Url::parse(always_blocked).unwrap();
        let err = is_safe_hls_subresource_uri(&lan_policy, &private_base, &cand, true)
            .expect_err("private HLS base must never access always-blocked hosts");
        assert!(
            matches!(err, MhsError::SsrfBlocked(_)),
            "expected SsrfBlocked for private->{always_blocked}, got {err:?}"
        );
    }

    // 4. Turning off AppConfig::allow_private_network_downloads blocks private->private segments
    lan_policy.update_config(AppConfig {
        allow_private_network_downloads: false,
        ..Default::default()
    });
    let err = is_safe_hls_subresource_uri(&lan_policy, &private_base, &dflix_seg, true)
        .expect_err("disabled private network downloads must block private HLS segment");
    assert!(matches!(err, MhsError::SsrfBlocked(_)));
}

#[tokio::test]
async fn wetransfer_local_bartender_404_returns_actionable_service_worker_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let h = hits_srv.clone();
            tokio::spawn(async move {
                h.fetch_add(1, Ordering::SeqCst);
                let mut buf = Vec::with_capacity(1024);
                let mut tmp = [0u8; 512];
                while let Ok(n) = tokio::io::AsyncReadExt::read(&mut sock, &mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let cfg = AppConfig {
        proxy_mode: "Manual".to_string(),
        use_http_proxy: true,
        proxy_address: "127.0.0.1".to_string(),
        proxy_port: i32::from(proxy_port),
        ..Default::default()
    };
    let policy = NetworkPolicyManager::with_components(
        cfg,
        Arc::new(NicBindingManager::new("")),
        LoopbackPolicy::Deny,
    );
    let pool = Arc::new(OverlappedDiskPool::default_pool().unwrap());
    let relay = Arc::new(BrowserRelayHub::new(pool.clone()));
    let engine = DynamicSegmentEngine::new(policy, pool, relay);

    let mut item = DownloadItem {
        url: "http://wetransfer.com/download/local-bartender/abc123/bundle.zip".into(),
        file_name: "bundle.zip".into(),
        save_directory: tmp.path().to_string_lossy().into_owned(),
        ..Default::default()
    };

    let err = engine
        .download_item(&mut item, CancellationToken::new(), None)
        .await
        .expect_err("WeTransfer local-bartender 404 must fail immediately");
    match err {
        MhsError::HttpStatus { status, message } => {
            assert_eq!(status, 404);
            assert!(
                message.contains("Service Worker"),
                "expected actionable Service Worker message, got: {message}"
            );
            assert!(
                message.contains("local-bartender"),
                "expected local-bartender context in message, got: {message}"
            );
        }
        other => panic!("expected MhsError::HttpStatus(404), got {other:?}"),
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "local-bartender 404 must short-circuit without HEAD fallback or worker retries"
    );
}
