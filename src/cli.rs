use std::path::PathBuf;
use std::str::FromStr;

use clap::Parser;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::error::ZipstreamError;
use crate::path::{StripMode, WrapMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripArg {
    Count(u32),
    Auto,
}

impl FromStr for StripArg {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else {
            s.parse::<u32>()
                .map(Self::Count)
                .map_err(|_| format!("invalid value for --strip-components: '{s}' (expected a non-negative integer or 'auto')"))
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "zipstream",
    version,
    about = "Downloads and extracts a ZIP file in a single pass with automatic parallel Range acceleration.",
    after_help = "Examples:\n  zipstream https://github.com/user/repo/archive/main.zip\n  zipstream https://example.com/data.zip -o /tmp/data\n  zipstream https://example.com/data.zip -o ./out --unwrap\n  zipstream https://example.com/data.zip --strip-components 1 -j 8"
)]
pub struct CliArgs {
    /// URL of the ZIP archive to download and extract
    pub url: String,

    /// Extract to directory
    #[arg(short = 'o', long = "output", default_value = ".")]
    pub output: PathBuf,

    /// Strip N leading path components, or 'auto' to collapse single-child folders
    #[arg(long = "strip-components", value_name = "N|auto")]
    pub strip_components: Option<StripArg>,

    /// Shorthand for --strip-components auto (collapse single-child leading folders)
    #[arg(long = "unwrap")]
    pub unwrap: bool,

    /// Always wrap entries in a generated directory
    #[arg(long = "wrap")]
    pub wrap: bool,

    /// Never wrap entries (extract directly)
    #[arg(long = "no-wrap")]
    pub no_wrap: bool,

    /// Output progress as NDJSON to stderr
    #[arg(long = "json")]
    pub json: bool,

    /// Max parallel HTTP connections/workers (1 forces single-stream mode)
    #[arg(short = 'j', long = "jobs", default_value_t = 4)]
    pub jobs: usize,

    /// Extra HTTP request header ("Name: Value"), repeatable
    #[arg(short = 'H', long = "header", value_name = "HEADER")]
    pub headers: Vec<String>,

    /// Max retries per Range request on transient network/5xx errors
    #[arg(long = "retries", default_value_t = 3)]
    pub retries: u32,

    /// Skip extracting files that already exist with matching size
    #[arg(long = "skip-existing")]
    pub skip_existing: bool,

    /// Only extract entries matching glob pattern (repeatable)
    #[arg(long = "include", value_name = "GLOB")]
    pub include: Vec<String>,

    /// Skip entries matching glob pattern (repeatable)
    #[arg(long = "exclude", value_name = "GLOB")]
    pub exclude: Vec<String>,

    /// List archive entries without extracting
    #[arg(short = 'l', long = "list")]
    pub list: bool,

    /// Print resolved extraction paths without writing files
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Print verbose diagnostic logs to stderr (HTTP ranges, timings, retries)
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub url: String,
    pub output_dir: PathBuf,
    pub strip_mode: StripMode,
    pub wrap_mode: WrapMode,
    pub json: bool,
    pub jobs: usize,
    pub headers: HeaderMap,
    pub retries: u32,
    pub skip_existing: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub list: bool,
    pub dry_run: bool,
    pub verbose: bool,
}

impl CliArgs {
    pub fn into_config(self) -> Result<RunConfig, ZipstreamError> {
        if self.wrap && self.no_wrap {
            return Err(ZipstreamError::Usage(
                "--wrap and --no-wrap are mutually exclusive".into(),
            ));
        }
        if self.unwrap && self.wrap {
            return Err(ZipstreamError::Usage(
                "--unwrap and --wrap are mutually exclusive".into(),
            ));
        }
        if self.unwrap && self.strip_components.is_some() {
            return Err(ZipstreamError::Usage(
                "--unwrap and --strip-components are mutually exclusive".into(),
            ));
        }
        if self.jobs == 0 {
            return Err(ZipstreamError::Usage("--jobs must be at least 1".into()));
        }

        let strip_mode = if self.unwrap {
            StripMode::Auto
        } else {
            match self.strip_components {
                None | Some(StripArg::Count(0)) => StripMode::None,
                Some(StripArg::Count(n)) => StripMode::Count(n),
                Some(StripArg::Auto) => StripMode::Auto,
            }
        };

        let wrap_mode = if self.wrap {
            WrapMode::Always
        } else if self.no_wrap {
            WrapMode::Never
        } else {
            WrapMode::Auto
        };

        let mut header_map = HeaderMap::new();
        for raw in &self.headers {
            let Some((name_str, val_str)) = raw.split_once(':') else {
                return Err(ZipstreamError::Usage(format!(
                    "invalid header '{raw}': expected 'Name: Value'"
                )));
            };
            let name = HeaderName::from_bytes(name_str.trim().as_bytes()).map_err(|e| {
                ZipstreamError::Usage(format!("invalid header name '{name_str}': {e}"))
            })?;
            let val = HeaderValue::from_str(val_str.trim()).map_err(|e| {
                ZipstreamError::Usage(format!("invalid header value for '{name_str}': {e}"))
            })?;
            header_map.append(name, val);
        }

        // Validate URL syntax early
        reqwest::Url::parse(&self.url)
            .map_err(|_| ZipstreamError::InvalidUrl(self.url.clone()))?;

        Ok(RunConfig {
            url: self.url,
            output_dir: self.output,
            strip_mode,
            wrap_mode,
            json: self.json,
            jobs: self.jobs,
            headers: header_map,
            retries: self.retries,
            skip_existing: self.skip_existing,
            include: self.include,
            exclude: self.exclude,
            list: self.list,
            dry_run: self.dry_run,
            verbose: self.verbose,
        })
    }
}
