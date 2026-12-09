# zipstream

A fast, low-resource CLI tool that downloads and extracts ZIP archives in a single pass — automatically using parallel HTTP Range downloads when supported and falling back to pipelined streaming when not. No temporary archive files on disk.

## Features

- **Automatic download acceleration** — probes with a single zero-waste `GET` (`Range: bytes=0-0`):
  - **Parallel Range mode** (when the server supports byte ranges): reads the Central Directory from the tail, coalesces small adjacent files into ~4 MB Range batches, splits large Store entries into adaptive segments (up to 96 MB) across separate TCP connections with resumable retries, and automatically steps down concurrency on HTTP `429`.
  - **Pipelined Streaming fallback** (when the server ignores/rejects `Range` or streams chunked responses): reuses the already-open HTTP response in a bounded async-read → SIMD-decompress → buffered-write pipeline.
- **Low, bounded resource usage** — fixed memory ceiling (~16–32 MB regardless of archive size), preallocated disk writes, SIMD Deflate (`zlib-rs`), and hardware-accelerated CRC32 (`crc32fast` with parallel `combine()`).
- **Store & Deflate + Zip64 + Data Descriptors** — full support for streaming bit-3 data descriptors (`compressed_size = 0`) and Zip64 archives.
- **Retries & resumability** — automatic exponential-backoff retries on transient Range failures, clean partial-file cleanup on `Ctrl-C`/errors, and `--skip-existing`.
- **Smart wrapping & unwrapping**:
  - Auto-wrap when extracting multi-root archives into `.` (`--wrap` / `--no-wrap` to override).
  - `--unwrap` / `--strip-components auto` to automatically collapse nested single-child folders.
- **Inspect & filter before downloading** — `--list`, `--dry-run`, `--include`, and `--exclude` (in Range mode, excluded entries are never downloaded).
- **Path traversal protection** — rejects `../`, absolute paths, drive prefixes, and NUL bytes.
- **TTY & JSON progress** — throttled TTY progress with active mode, throughput (MB/s), and ETA; `--json` emits valid escaped NDJSON to stderr.

## Installation

### Homebrew (macOS & Linux)

```sh
brew install refo/tap/zipstream
```

### Linux / macOS (shell script)

```sh
curl -fsSL https://raw.githubusercontent.com/refo/zipstream/main/install.sh | sh
```

Or install to a custom directory:

```sh
INSTALL_DIR=~/.local/bin curl -fsSL https://raw.githubusercontent.com/refo/zipstream/main/install.sh | sh
```

### Windows (Scoop)

```powershell
scoop bucket add refo https://github.com/refo/scoop-bucket
scoop install zipstream
```

### Download binaries

Pre-built binaries for all platforms are available on the [Releases](https://github.com/refo/zipstream/releases) page.

### Build from source

Requires Rust (stable, edition 2024):

```sh
git clone https://github.com/refo/zipstream.git
cd zipstream
cargo build --release
```

The binary will be at `target/release/zipstream`.

## Usage

```
zipstream <url> [options]
```

### Options

| Flag | Description |
|------|-------------|
| `-o, --output <dir>` | Extract to directory (default: `.`) |
| `--strip-components <n\|auto>` | Strip `N` leading path components, or `auto` to collapse single-child folders |
| `--unwrap` | Shorthand for `--strip-components auto` |
| `--wrap` | Always wrap entries in a generated directory |
| `--no-wrap` | Never wrap entries (extract directly) |
| `-j, --jobs <n>` | Max parallel connections/workers (default: `4`; `1` forces streaming mode; automatically steps down on HTTP 429) |
| `-H, --header <"Name: Value">` | Custom HTTP request header (repeatable) |
| `--retries <n>` | Max retries per Range request on transient errors (default: `3`) |
| `--skip-existing` | Skip files that already exist with matching size |
| `--include <glob>` | Only extract matching entries (repeatable) |
| `--exclude <glob>` | Skip matching entries (repeatable) |
| `-l, --list` | List archive entries and sizes without extracting |
| `--dry-run` | Print resolved output paths without writing files |
| `--json` | Output progress as NDJSON to stderr |
| `-v, --verbose` | Print verbose diagnostic logs to stderr (ranges, segments, timings) |
| `-h, --help` | Show help |
| `-V, --version` | Show version |

### Examples

```sh
# Extract a GitHub repo archive (auto-falls back to pipelined streaming)
zipstream https://github.com/user/repo/archive/main.zip

# Extract into a folder and automatically collapse nested wrapper folders
zipstream https://example.com/season-pack.zip -o "./Show (2024)" --unwrap

# List contents of a remote ZIP without downloading payloads
zipstream https://example.com/large.zip --list

# Only download .mkv files, skipping Sample/ directories, with 8 parallel connections
zipstream https://example.com/media.zip -o ./media --include "*.mkv" --exclude "Sample/" -j 8

# Send an auth header without exposing tokens in the URL
zipstream https://example.com/private.zip -H "Authorization: Bearer $TOKEN" -o ./out
```

### JSON output

With `--json`, progress is emitted as [NDJSON](https://github.com/ndjson/ndjson-spec) (one JSON object per line) to stderr:

```jsonl
{"type":"progress","file":"repo-main/large-file.bin","bytes_downloaded":65536,"bytes_total":1048576,"percent":6}
{"type":"extract","file":"repo-main/large-file.bin","bytes_downloaded":131072,"bytes_total":1048576,"percent":12}
{"type":"done","files_extracted":42,"bytes_downloaded":1048576,"output":"/tmp/out","mode":"parallel 8x"}
```

Event types:
- **`progress`** — periodic update during extraction (throttled)
- **`extract`** — file extraction completed
- **`warning`** — non-fatal issue (unsupported compression, bad filename)
- **`error`** — fatal error with `message` field
- **`done`** — extraction finished successfully (includes `mode`)

When total size is available, `progress` and `extract` events include `bytes_total` and `percent` fields.

### Auto-wrapping & unwrapping

By default, `zipstream` wraps extracted entries in a containing directory only when **both**:

1. you are extracting into the current working directory (no `-o` flag), and
2. the archive has multiple top-level entries.

Pass `--wrap` to always wrap, `--no-wrap` to never wrap, or `--unwrap` (`--strip-components auto`) to collapse leading single-child directories until a directory contains files or multiple subdirectories.

The wrapper directory name is derived in this order:

1. The `filename=` field of the `Content-Disposition` response header (if present), with `.zip` stripped
2. The last path segment of the URL, with query string and `.zip` stripped
3. `zipstream-YYYYMMDD-HHMMSS` (UTC)

If the chosen name collides with an existing directory, a numeric suffix (`-1`, `-2`, ...) is appended.

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Usage error |
| 2 | Network/HTTP error |
| 3 | ZIP format / CRC / encryption error |
| 4 | I/O error |
| 130 | Interrupted (`Ctrl-C`) |

## How it works

1. **Zero-waste probe:** `zipstream` sends `GET` with `Range: bytes=0-0`:
   - If the server responds `206 Partial Content` with a total size, `zipstream` fetches the Central Directory from the end of the archive and switches to **Parallel Range Mode** — coalescing small adjacent entries into 4 MB Range batches and splitting large entries across parallel connections (direct `pwrite` + parallel CRC32 combine for Store; bounded reorder window + SIMD inflate for Deflate).
   - If the server responds `200 OK` (ignoring `Range`), `zipstream` immediately streams that open response through a **Pipelined Streaming Extractor** parsing Local File Headers sequentially — zero wasted requests.
   - If the server rejects `Range` (`400`/`416`/`501`), `zipstream` retries once as a plain `GET` in streaming mode.

## Limitations

- Encrypted ZIPs are rejected (exit code `3`)
- Compression methods other than Store (0) and Deflate (8) are skipped with a warning
- Multi-disk archives are not supported

## License

MIT
