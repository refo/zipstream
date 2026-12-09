use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use crc32fast::Hasher;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

#[derive(Clone, Copy)]
enum ServerMode {
    /// Supports Range (206), rejects HEAD with 404 (like signed/dynamic CDNs).
    RangeHead404,
    /// Ignores Range header, always returns 200 OK full body.
    IgnoreRange,
    /// Returns 416/501 when Range header is present; 200 OK without Range.
    RejectRange(StatusCode),
}

#[derive(Clone)]
struct MockState {
    data: Arc<Vec<u8>>,
    mode: ServerMode,
    content_disposition: Option<String>,
    required_header: Option<(String, String)>,
    fail_range_remaining: Arc<AtomicUsize>,
    range_requests: Arc<AtomicUsize>,
    total_requests: Arc<AtomicUsize>,
}

async fn handle_zip(State(st): State<MockState>, method: Method, headers: HeaderMap) -> Response {
    st.total_requests.fetch_add(1, Ordering::SeqCst);

    if let Some((ref name, ref expected)) = st.required_header {
        let ok = headers
            .get(name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(|v| v == expected)
            .unwrap_or(false);
        if !ok {
            return Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(Body::empty())
                .unwrap();
        }
    }

    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    }

    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let mut builder = Response::builder();
    if let Some(cd) = &st.content_disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, cd.as_str());
    }

    match (st.mode, range_hdr) {
        (ServerMode::RangeHead404, Some(rh)) => {
            st.range_requests.fetch_add(1, Ordering::SeqCst);
            // Inject transient 503 on non-probe range requests when configured
            if rh != "bytes=0-0"
                && st
                    .fail_range_remaining
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                        if v > 0 { Some(v - 1) } else { None }
                    })
                    .is_ok()
            {
                return Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(Body::empty())
                    .unwrap();
            }

            let total = st.data.len();
            let (start, end) = parse_range(&rh, total);
            let slice = st.data[start..=end].to_vec();
            builder
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .header(header::CONTENT_LENGTH, slice.len().to_string())
                .body(Body::from(slice))
                .unwrap()
        }
        (ServerMode::RejectRange(code), Some(_)) => Response::builder()
            .status(code)
            .body(Body::empty())
            .unwrap(),
        (_, _) => {
            let body = (*st.data).clone();
            builder
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, HeaderValue::from(body.len()))
                .body(Body::from(body))
                .unwrap()
        }
    }
}

async fn spawn_chunked_server(data: Vec<u8>) -> (SocketAddr, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let reqs = Arc::new(AtomicUsize::new(0));
    let reqs_clone = reqs.clone();
    let data = Arc::new(data);

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            reqs_clone.fetch_add(1, Ordering::SeqCst);
            let data = data.clone();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf).await;
                let header = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(header.as_bytes()).await;
                for chunk in data.chunks(16 * 1024) {
                    let prefix = format!("{:x}\r\n", chunk.len());
                    let _ = sock.write_all(prefix.as_bytes()).await;
                    let _ = sock.write_all(chunk).await;
                    let _ = sock.write_all(b"\r\n").await;
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
                let _ = sock.shutdown().await;
            });
        }
    });

    (addr, reqs)
}

fn parse_range(hdr: &str, total: usize) -> (usize, usize) {
    let spec = hdr.strip_prefix("bytes=").unwrap();
    let (s, e) = spec.split_once('-').unwrap();
    let start: usize = s.parse().unwrap();
    let end: usize = if e.is_empty() {
        total - 1
    } else {
        e.parse::<usize>().unwrap().min(total - 1)
    };
    (start, end)
}

async fn spawn_server(state: MockState) -> (SocketAddr, MockState) {
    let app = Router::new()
        .route("/archive.zip", any(handle_zip))
        .route("/custom/my-pack.zip", any(handle_zip))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, state)
}

fn build_zip(entries: &[(&str, &[u8], CompressionMethod, Option<u32>)], zip64: bool) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        for (name, data, method, perm) in entries {
            let mut opts = SimpleFileOptions::default()
                .compression_method(*method)
                .large_file(zip64);
            if let Some(p) = perm {
                opts = opts.unix_permissions(*p);
            }
            if name.ends_with('/') {
                zw.add_directory(*name, opts).unwrap();
            } else {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

/// Hand-craft a valid ZIP using bit-3 Data Descriptor with `compressed_size == 0`
/// and `crc32 == 0` in the Local File Header (like live-streamed ZIP generators).
fn build_streaming_data_descriptor_zip(entries: &[(&str, &[u8])], with_sig: bool, zip64_desc: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for (name, raw_data) in entries {
        let lfh_offset = out.len() as u32;
        let mut hasher = Hasher::new();
        hasher.update(raw_data);
        let crc = hasher.finalize();

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw_data).unwrap();
        let compressed = enc.finish().unwrap();

        // Local File Header with bit 3 set and crc/sizes == 0
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&(1u16 << 3).to_le_bytes()); // bit 3 = data descriptor
        out.extend_from_slice(&8u16.to_le_bytes()); // deflate
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&0u32.to_le_bytes()); // crc = 0 in LFH
        out.extend_from_slice(&0u32.to_le_bytes()); // compressed = 0 in LFH
        out.extend_from_slice(&0u32.to_le_bytes()); // uncompressed = 0 in LFH
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&compressed);

        // Data Descriptor
        if with_sig {
            out.extend_from_slice(&[0x50, 0x4b, 0x07, 0x08]);
        }
        out.extend_from_slice(&crc.to_le_bytes());
        if zip64_desc {
            out.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
            out.extend_from_slice(&(raw_data.len() as u64).to_le_bytes());
        } else {
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(raw_data.len() as u32).to_le_bytes());
        }

        // Central Directory Header
        cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&(1u16 << 3).to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(raw_data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = vec![0u8; len];
    for b in &mut out {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x & 0xff) as u8;
    }
    out
}

fn bin_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zipstream"))
}

fn make_state(data: Vec<u8>, mode: ServerMode) -> MockState {
    MockState {
        data: Arc::new(data),
        mode,
        content_disposition: None,
        required_header: None,
        fail_range_remaining: Arc::new(AtomicUsize::new(0)),
        range_requests: Arc::new(AtomicUsize::new(0)),
        total_requests: Arc::new(AtomicUsize::new(0)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn range_mode_extracts_store_deflate_zip64_and_permissions() {
    let payload_a = b"hello store world!".repeat(100);
    let payload_b = b"hello deflate world! ".repeat(500);
    let zip_bytes = build_zip(
        &[
            ("root/", &[], CompressionMethod::Stored, Some(0o755)),
            ("root/script.sh", &payload_a, CompressionMethod::Stored, Some(0o755)),
            ("root/notes.txt", &payload_b, CompressionMethod::Deflated, Some(0o644)),
        ],
        true, // Zip64 enabled
    );

    let (addr, _st) = spawn_server(make_state(zip_bytes, ServerMode::RangeHead404)).await;
    let tmp = tempfile::tempdir().unwrap();

    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(tmp.path().join("root/script.sh")).unwrap(), payload_a);
    assert_eq!(fs::read(tmp.path().join("root/notes.txt")).unwrap(), payload_b);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(tmp.path().join("root/script.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "executable bit should be preserved");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn range_mode_chunked_large_store_and_deflate_with_retry() {
    // > 9 MB incompressible data triggers LARGE_FILE_THRESHOLD (8 MB) for BOTH Store and Deflate
    let big_store = pseudo_random_bytes(9 * 1024 * 1024 + 137, 0x1234_5678_9abc_def0);
    let big_deflate = pseudo_random_bytes(9 * 1024 * 1024 + 521, 0xfedc_ba98_7654_3210);
    let zip_bytes = build_zip(
        &[
            ("media/video.mkv", &big_store, CompressionMethod::Stored, None),
            ("media/archive.bin", &big_deflate, CompressionMethod::Deflated, None),
        ],
        false,
    );

    let state = make_state(zip_bytes, ServerMode::RangeHead404);
    // Force first 2 range requests to return 503 to verify retry logic!
    state.fail_range_remaining.store(2, Ordering::SeqCst);
    let (addr, _st) = spawn_server(state).await;

    let tmp = tempfile::tempdir().unwrap();
    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
            "-j",
            "4",
            "--retries",
            "4",
        ])
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(tmp.path().join("media/video.mkv")).unwrap(), big_store);
    assert_eq!(fs::read(tmp.path().join("media/archive.bin")).unwrap(), big_deflate);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn range_coalescing_batches_many_small_files() {
    let mut owned: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..150 {
        owned.push((
            format!("repo/dir{}/file_{i}.txt", i % 5),
            format!("content of file {i}\n").repeat(20).into_bytes(),
        ));
    }
    let refs: Vec<(&str, &[u8], CompressionMethod, Option<u32>)> = owned
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice(), CompressionMethod::Deflated, None))
        .collect();
    let zip_bytes = build_zip(&refs, false);

    let state = make_state(zip_bytes, ServerMode::RangeHead404);
    let (addr, st) = spawn_server(state).await;
    let tmp = tempfile::tempdir().unwrap();

    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // 150 small files should be fetched in far fewer than 150 Range requests (probe + tail + 1 batch = 3!)
    let range_reqs = st.range_requests.load(Ordering::SeqCst);
    assert!(
        range_reqs <= 5,
        "expected coalesced batches (<=5 range requests), got {range_reqs}"
    );
    assert_eq!(
        fs::read(tmp.path().join("repo/dir0/file_0.txt")).unwrap(),
        owned[0].1
    );
    assert_eq!(
        fs::read(tmp.path().join("repo/dir4/file_149.txt")).unwrap(),
        owned[149].1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_fallback_on_ignore_range_reject_range_and_chunked() {
    let zip_bytes = build_zip(
        &[
            ("a.txt", b"alpha", CompressionMethod::Deflated, None),
            ("sub/b.txt", b"beta", CompressionMethod::Stored, None),
        ],
        false,
    );

    for (mode, expected_max_reqs) in [
        (ServerMode::IgnoreRange, 1usize), // Zero wasted request: reuses 200 OK from Range probe!
        (ServerMode::RejectRange(StatusCode::RANGE_NOT_SATISFIABLE), 2),
        (ServerMode::RejectRange(StatusCode::NOT_IMPLEMENTED), 2),
    ] {
        let state = make_state(zip_bytes.clone(), mode);
        let (addr, st) = spawn_server(state).await;
        let tmp = tempfile::tempdir().unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                tmp.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(fs::read(tmp.path().join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(tmp.path().join("sub/b.txt")).unwrap(), b"beta");
        assert!(
            st.total_requests.load(Ordering::SeqCst) <= expected_max_reqs,
            "too many requests for streaming fallback"
        );
    }

    // Chunked transfer encoding (no Content-Length)
    let (addr, reqs) = spawn_chunked_server(zip_bytes).await;
    let tmp = tempfile::tempdir().unwrap();
    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(tmp.path().join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(tmp.path().join("sub/b.txt")).unwrap(), b"beta");
    assert_eq!(reqs.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_handles_bit3_data_descriptor_zero_size_32bit_and_zip64() {
    for (with_sig, zip64_desc) in [(true, false), (false, false), (true, true)] {
        let zip_bytes = build_streaming_data_descriptor_zip(
            &[
                ("dir/one.txt", b"first streamed entry with bit 3!"),
                ("dir/two.txt", &b"second entry repeated ".repeat(200)),
            ],
            with_sig,
            zip64_desc,
        );
        let (addr, _) = spawn_chunked_server(zip_bytes).await;
        let tmp = tempfile::tempdir().unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                tmp.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert!(
            out.status.success(),
            "with_sig={with_sig}, zip64={zip64_desc}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(tmp.path().join("dir/one.txt")).unwrap(),
            b"first streamed entry with bit 3!"
        );
        assert_eq!(
            fs::read(tmp.path().join("dir/two.txt")).unwrap(),
            b"second entry repeated ".repeat(200)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unwrap_collapses_nested_single_dirs_in_both_modes() {
    let zip_bytes = build_zip(
        &[
            ("Outer/", &[], CompressionMethod::Stored, None),
            ("Outer/Inner/", &[], CompressionMethod::Stored, None),
            ("Outer/Inner/Season 1/E01.mkv", b"ep1", CompressionMethod::Stored, None),
            ("Outer/Inner/Season 2/E01.mkv", b"ep2", CompressionMethod::Stored, None),
        ],
        false,
    );

    for mode in [ServerMode::RangeHead404, ServerMode::IgnoreRange] {
        let (addr, _) = spawn_server(make_state(zip_bytes.clone(), mode)).await;
        let tmp = tempfile::tempdir().unwrap();
        // Put a pre-existing file in output dir to verify streaming staging doesn't interfere with it!
        fs::write(tmp.path().join("existing.txt"), b"keep-me").unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                tmp.path().to_str().unwrap(),
                "--unwrap",
            ])
            .output()
            .unwrap();

        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(fs::read(tmp.path().join("Season 1/E01.mkv")).unwrap(), b"ep1");
        assert_eq!(fs::read(tmp.path().join("Season 2/E01.mkv")).unwrap(), b"ep2");
        assert_eq!(fs::read(tmp.path().join("existing.txt")).unwrap(), b"keep-me");
        assert!(!tmp.path().join("Outer").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrap_matrix_and_content_disposition_naming() {
    let multi_root = build_zip(
        &[
            ("file1.txt", b"1", CompressionMethod::Stored, None),
            ("file2.txt", b"2", CompressionMethod::Stored, None),
        ],
        false,
    );

    let mut state = make_state(multi_root, ServerMode::RangeHead404);
    state.content_disposition = Some("attachment; filename=\"My.Cool.Archive.zip\"".into());
    let (addr, _) = spawn_server(state).await;

    // 1. Default auto-wrap in cwd (.) with multi-root -> wraps in My.Cool.Archive
    let cwd_tmp = tempfile::tempdir().unwrap();
    let out = bin_cmd()
        .current_dir(cwd_tmp.path())
        .args([&format!("http://{addr}/custom/my-pack.zip")])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        fs::read(cwd_tmp.path().join("My.Cool.Archive/file1.txt")).unwrap(),
        b"1"
    );

    // 2. Running again collides -> My.Cool.Archive-1
    let out2 = bin_cmd()
        .current_dir(cwd_tmp.path())
        .args([&format!("http://{addr}/custom/my-pack.zip")])
        .output()
        .unwrap();
    assert!(out2.status.success());
    assert_eq!(
        fs::read(cwd_tmp.path().join("My.Cool.Archive-1/file2.txt")).unwrap(),
        b"2"
    );

    // 3. With -o <dir>, default auto does NOT wrap
    let out_dir = tempfile::tempdir().unwrap();
    let out3 = bin_cmd()
        .args([
            &format!("http://{addr}/custom/my-pack.zip"),
            "-o",
            out_dir.path().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out3.status.success());
    assert_eq!(fs::read(out_dir.path().join("file1.txt")).unwrap(), b"1");
    assert!(!out_dir.path().join("My.Cool.Archive").exists());

    // 4. With -o <dir> --wrap -> wraps inside <dir>/My.Cool.Archive
    let out_dir2 = tempfile::tempdir().unwrap();
    let out4 = bin_cmd()
        .args([
            &format!("http://{addr}/custom/my-pack.zip"),
            "-o",
            out_dir2.path().to_str().unwrap(),
            "--wrap",
        ])
        .output()
        .unwrap();
    assert!(out4.status.success());
    assert_eq!(
        fs::read(out_dir2.path().join("My.Cool.Archive/file1.txt")).unwrap(),
        b"1"
    );

    // 5. With --no-wrap in cwd -> extracts directly into cwd
    let cwd_nowrap = tempfile::tempdir().unwrap();
    let out5 = bin_cmd()
        .current_dir(cwd_nowrap.path())
        .args([&format!("http://{addr}/custom/my-pack.zip"), "--no-wrap"])
        .output()
        .unwrap();
    assert!(out5.status.success());
    assert_eq!(fs::read(cwd_nowrap.path().join("file1.txt")).unwrap(), b"1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filters_skip_existing_list_dry_run_headers_and_json_escaping() {
    let zip_bytes = build_zip(
        &[
            ("Show/ep1.mkv", b"video-data-1", CompressionMethod::Stored, None),
            ("Show/Sample/sample.mkv", b"sample-video", CompressionMethod::Stored, None),
            ("Show/readme.nfo", b"info", CompressionMethod::Stored, None),
            ("Show/quote\"and\\slash.mkv", b"weird-name", CompressionMethod::Stored, None),
        ],
        false,
    );

    let mut state = make_state(zip_bytes, ServerMode::RangeHead404);
    state.required_header = Some(("x-api-key".into(), "secret123".into()));
    let (addr, _) = spawn_server(state).await;

    // Missing auth header -> HTTP 401 -> exit code 2
    let unauth = bin_cmd()
        .args([&format!("http://{addr}/archive.zip"), "--list"])
        .output()
        .unwrap();
    assert_eq!(unauth.status.code(), Some(2));

    // --list with auth header + filters
    let list = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-H",
            "X-Api-Key: secret123",
            "--list",
            "--include",
            "*.mkv",
            "--exclude",
            "Sample/",
        ])
        .output()
        .unwrap();
    assert!(list.status.success(), "stderr: {}", String::from_utf8_lossy(&list.stderr));
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("Show/ep1.mkv"));
    assert!(!list_out.contains("sample.mkv"));
    assert!(!list_out.contains("readme.nfo"));

    // --dry-run creates no files
    let dry_tmp = tempfile::tempdir().unwrap();
    let dry = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-H",
            "X-Api-Key: secret123",
            "-o",
            dry_tmp.path().to_str().unwrap(),
            "--dry-run",
            "--include",
            "*.mkv",
            "--exclude",
            "Sample/",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert_eq!(fs::read_dir(dry_tmp.path()).unwrap().count(), 0);

    // Extract with --json (tests JSON escaping on filename containing quote)
    let tmp = tempfile::tempdir().unwrap();
    let ext = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-H",
            "X-Api-Key: secret123",
            "-o",
            tmp.path().to_str().unwrap(),
            "--include",
            "*.mkv",
            "--exclude",
            "Sample/",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(ext.status.success(), "stderr: {}", String::from_utf8_lossy(&ext.stderr));
    let stderr_str = String::from_utf8_lossy(&ext.stderr);
    let mut saw_done = false;
    for line in stderr_str.lines() {
        let v: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("invalid JSON line '{line}': {e}"));
        if v["type"] == "done" {
            saw_done = true;
            assert_eq!(v["files_extracted"], 2);
        }
    }
    assert!(saw_done);
    assert!(tmp.path().join("Show/ep1.mkv").exists());
    assert!(!tmp.path().join("Show/Sample/sample.mkv").exists());
    assert!(!tmp.path().join("Show/readme.nfo").exists());

    // --skip-existing skips re-downloading already extracted files
    let skip_out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-H",
            "X-Api-Key: secret123",
            "-o",
            tmp.path().to_str().unwrap(),
            "--include",
            "*.mkv",
            "--exclude",
            "Sample/",
            "--skip-existing",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(skip_out.status.success());
    let skip_stderr = String::from_utf8_lossy(&skip_out.stderr);
    let last_line = skip_stderr.lines().last().unwrap();
    let done: serde_json::Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(done["files_extracted"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crc_mismatch_returns_exit_3_and_cleans_partial_file() {
    let mut zip_bytes = build_zip(&[("corrupt.bin", b"hello crc world", CompressionMethod::Stored, None)], false);
    // Corrupt one byte of the stored payload ("hello crc world")
    let needle = b"hello crc world";
    let pos = zip_bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    zip_bytes[pos] ^= 0xff;

    for mode in [ServerMode::RangeHead404, ServerMode::IgnoreRange] {
        let (addr, _) = spawn_server(make_state(zip_bytes.clone(), mode)).await;
        let tmp = tempfile::tempdir().unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                tmp.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert_eq!(
            out.status.code(),
            Some(3),
            "expected exit 3 on CRC mismatch, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !tmp.path().join("corrupt.bin").exists(),
            "corrupt file should be removed after CRC mismatch"
        );
    }
}

#[test]
fn cli_flag_conflicts_exit_code_1() {
    let cases: &[&[&str]] = &[
        &["https://example.com/a.zip", "--wrap", "--no-wrap"],
        &["https://example.com/a.zip", "--wrap", "--unwrap"],
        &["https://example.com/a.zip", "--unwrap", "--strip-components", "1"],
        &["https://example.com/a.zip", "-j", "0"],
        &["not-a-url"],
    ];
    for args in cases {
        let out = bin_cmd().args(*args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "args {:?} should exit 1, stderr: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // --help exits 0
    let help = bin_cmd().arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_traversal_entries_are_skipped_safely() {
    let zip_bytes = build_zip(
        &[
            ("../escape.txt", b"evil", CompressionMethod::Stored, None),
            ("/abs.txt", b"evil2", CompressionMethod::Stored, None),
            ("safe/good.txt", b"ok", CompressionMethod::Stored, None),
        ],
        false,
    );

    for mode in [ServerMode::RangeHead404, ServerMode::IgnoreRange] {
        let (addr, _) = spawn_server(make_state(zip_bytes.clone(), mode)).await;
        let outer = tempfile::tempdir().unwrap();
        let target = outer.path().join("extract");
        fs::create_dir(&target).unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                target.to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(fs::read(target.join("safe/good.txt")).unwrap(), b"ok");
        assert!(!outer.path().join("escape.txt").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_zip_returns_exit_3() {
    let mut zip_bytes = build_zip(&[("secret.txt", b"hello", CompressionMethod::Stored, None)], false);
    // Set encryption bit (bit 0) in both LFH flags (offset 6) and CDFH flags
    zip_bytes[6] |= 1;
    let cd_sig = [0x50, 0x4b, 0x01, 0x02];
    let cd_pos = zip_bytes.windows(4).position(|w| w == cd_sig).unwrap();
    zip_bytes[cd_pos + 8] |= 1;

    for mode in [ServerMode::RangeHead404, ServerMode::IgnoreRange] {
        let (addr, _) = spawn_server(make_state(zip_bytes.clone(), mode)).await;
        let tmp = tempfile::tempdir().unwrap();

        let out = bin_cmd()
            .args([
                &format!("http://{addr}/archive.zip"),
                "-o",
                tmp.path().to_str().unwrap(),
            ])
            .output()
            .unwrap();

        assert_eq!(
            out.status.code(),
            Some(3),
            "expected exit 3 on encrypted zip, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deflate_chunk_failure_does_not_deadlock() {
    // > 36 MB incompressible Deflate file (> 8 chunks of 4 MB) so window_sem fills up
    let big_deflate = pseudo_random_bytes(37 * 1024 * 1024, 0x9988_7766_5544_3322);
    let zip_bytes = Arc::new(build_zip(
        &[("big.bin", &big_deflate, CompressionMethod::Deflated, None)],
        false,
    ));

    // Custom handler: allow probe, tail/CD, LFH prefix, and chunks 1..N, but ALWAYS fail chunk 0!
    let data_for_srv = zip_bytes.clone();
    let app = Router::new().route(
        "/archive.zip",
        any(move |headers: HeaderMap| {
            let data = data_for_srv.clone();
            async move {
                let rh = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let total = data.len();
                let (start, end) = parse_range(rh, total);
                // Chunk 0 of payload starts right after LFH (~37 bytes) and is 4 MB long
                if start > 0 && start < 1024 && (end - start + 1) >= 1024 * 1024 {
                    return Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::empty())
                        .unwrap();
                }
                let slice = data[start..=end].to_vec();
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                    .body(Body::from(slice))
                    .unwrap()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
            "-j",
            "4",
            "--retries",
            "0",
        ])
        .output()
        .unwrap();

    assert!(
        started.elapsed().as_secs() < 10,
        "deflate chunk failure deadlocked or took too long"
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!tmp.path().join("big.bin").exists());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigint_exits_promptly_and_cleans_partial_files() {
    let big_store = pseudo_random_bytes(10 * 1024 * 1024, 0x1111_2222_3333_4444);
    let zip_bytes = Arc::new(build_zip(
        &[("movie.mkv", &big_store, CompressionMethod::Stored, None)],
        false,
    ));

    // Serve probe + EOCD/CD + LFH normally, then stall chunk requests forever
    let data_for_srv = zip_bytes.clone();
    let app = Router::new().route(
        "/archive.zip",
        any(move |headers: HeaderMap| {
            let data = data_for_srv.clone();
            async move {
                let rh = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let total = data.len();
                let (start, end) = parse_range(rh, total);
                let len = end - start + 1;
                if len >= 1024 * 1024 {
                    // Stall indefinitely to simulate a hung CDN socket
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                }
                let slice = data[start..=end].to_vec();
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                    .body(Body::from(slice))
                    .unwrap()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let mut child = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
            "-j",
            "4",
        ])
        .spawn()
        .unwrap();

    // Wait briefly until zipstream has created the preallocated file and is stalled on chunks
    let target_file = tmp.path().join("movie.mkv");
    for _ in 0..40 {
        if target_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-INT", &pid]).status();

    let started = std::time::Instant::now();
    let status = child.wait().unwrap();
    assert!(
        started.elapsed().as_secs() < 3,
        "SIGINT did not exit promptly"
    );
    assert_eq!(status.code(), Some(130));
    assert!(
        !target_file.exists(),
        "partial file should be cleaned up on SIGINT"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn adaptive_429_stepdown_recovers_from_strict_concurrency_limit() {
    let big_store = pseudo_random_bytes(25 * 1024 * 1024, 0xaaaa_bbbb_cccc_dddd);
    let zip_bytes = Arc::new(build_zip(
        &[("episode.mkv", &big_store, CompressionMethod::Stored, None)],
        false,
    ));

    let in_flight = Arc::new(AtomicUsize::new(0));
    let saw_429 = Arc::new(AtomicUsize::new(0));
    let data_for_srv = zip_bytes.clone();
    let in_flight_srv = in_flight.clone();
    let saw_429_srv = saw_429.clone();

    let app = Router::new().route(
        "/archive.zip",
        any(move |headers: HeaderMap| {
            let data = data_for_srv.clone();
            let in_flight = in_flight_srv.clone();
            let saw_429 = saw_429_srv.clone();
            async move {
                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                struct Guard(Arc<AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::SeqCst);
                    }
                }
                let _g = Guard(in_flight);

                let rh = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let total = data.len();
                let (start, end) = parse_range(rh, total);
                let len = end - start + 1;

                // Simulate a strict CDN that rejects >2 concurrent large segment downloads with 429
                if len >= 1024 * 1024 {
                    if active > 2 {
                        saw_429.fetch_add(1, Ordering::SeqCst);
                        return Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header(header::RETRY_AFTER, "1")
                            .body(Body::empty())
                            .unwrap();
                    }
                    // Hold briefly so concurrent workers overlap and trigger the limit
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                }

                let slice = data[start..=end].to_vec();
                Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                    .header(header::CONTENT_LENGTH, slice.len().to_string())
                    .body(Body::from(slice))
                    .unwrap()
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let out = bin_cmd()
        .args([
            &format!("http://{addr}/archive.zip"),
            "-o",
            tmp.path().to_str().unwrap(),
            "-j",
            "8",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "should recover from 429 via step-down, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(tmp.path().join("episode.mkv")).unwrap(), big_store);
    assert!(
        saw_429.load(Ordering::SeqCst) > 0,
        "test should have triggered at least one 429"
    );
}

#[allow(dead_code)]
fn _assert_map_helper(_m: HashMap<String, Vec<u8>>, _p: &Path) {}
