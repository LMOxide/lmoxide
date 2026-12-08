//! HTTP services the stock client needs: control (LocalConfig.xml, PatchInfoClient.txt), patch
//! (client files and RDB resources), the funnel tracker, the chat filter and the login page.
//! (Moved here from `lmoxide-server`'s `http.rs` when the patch server became its own process.)
//!
//! URL layout, relative to `http://<public_host>:<public_http_port>`:
//! - `/control/<folder>/LocalConfig.xml`, `/control/<folder>/PatchInfoClient.txt`
//! - `/patch/...` - files from the installed client
//! - `/track?category=...` - analytics pings, logged and ignored
//! - `/rest/chat_filter` - the chat filter the patched executable asks
//! - `/banner` - the patcher window's banner list (also patched in), `/banner/<file>` its images
//! - `/auth/` - the login page, `/client-kit.tar.gz` - the Linux client kit
//!
//! The Windows client files served here are the same as in the LMOxide `windows` manifest
//! (patched LMO.exe included), so the stock in-client patcher and an LMOxide patcher never
//! "repair" each other's work.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use axum::{
    body::Body,
    extract::{Path, Query, RawQuery, State},
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use tracing::{debug, info, warn};

use crate::{App, Config, install::Tree};

/// The folder name the client appends to `ControlHttpPatchAddr`/`HttpPatchAddr`.
pub const PATCH_FOLDER: &str = "lmo_live";
/// Patch version of the last live build (matches the shipped client's `LocalConfig.xml`): the
/// md5 of its LMO.exe, prefixed with "x".
const PATCH_VERSION: &str = "xeefee462924c2cb689283928e67e6519";
const PATCH_INFO_CLIENT: &str = include_str!("../../../data/PatchInfoClient.txt");
/// Download list the Windows client patches against (see `PatchInfoClient.txt`).
const PLATFORM_DOWNLOAD_LIST: &str = "DownloadList-CLIENT-Windows32-SSE2DXT-modelQ0";

pub struct StockState {
    /// Lower-case resource hash -> file in the client's `RDB/` tree.
    rdb: HashMap<String, PathBuf>,
    /// `PatchInfoClient.txt`, with the platform download list hash pointing at `download_list`
    /// and the client file list hashes at `file_list`.
    patch_info: String,
    /// `PatchVersion` for LocalConfig.xml (follows the served LMO.exe, see `rebuild_file_list`).
    pub patch_version: String,
    /// Content-addressed patch files (`/patch/rdb/full/<md5>`): download lists and the RDB
    /// hash index.
    full: HashMap<String, Vec<u8>>,
    /// Content-addressed client files (`/patch/client/<md5>`): the top-level files of
    /// `FileList.bin` as served (patched LMO.exe included).
    client_files: HashMap<String, PathBuf>,
    pub local_config: String,
    /// Each game mode's LocalConfig.xml (`--modes`), by mode id.
    pub mode_configs: std::collections::BTreeMap<String, String>,
}

/// Fallback for files the archived client lacks: Funcom's patch server (still online as of
/// 2026-10) with a local cache, so each file is downloaded at most once.
///
/// Anyone can make the patch server ask upstream, so fetches are bounded: paths of plain
/// characters only, [`UPSTREAM_TIMEOUT`], at most [`MAX_UPSTREAM_BYTES`] per file,
/// [`UPSTREAM_FETCHES`] at a time, and a miss isn't asked again for [`MISS_TTL`].
pub struct Upstream {
    pub base: String,
    pub cache: PathBuf,
    client: reqwest::Client,
    fetches: tokio::sync::Semaphore,
    /// Paths upstream didn't have (or failed), and when: not asked again for [`MISS_TTL`].
    misses: std::sync::Mutex<HashMap<String, std::time::Instant>>,
}

/// How long one upstream request may take, body included.
const UPSTREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Largest file taken from upstream (its biggest RDB resources are a few MB).
const MAX_UPSTREAM_BYTES: usize = 64 << 20;
/// Upstream requests running at once.
const UPSTREAM_FETCHES: usize = 4;
/// How long an upstream miss is remembered.
const MISS_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Misses remembered at most (expired ones are dropped first, then all of them).
const MAX_MISSES: usize = 10_000;

impl Upstream {
    pub fn new(base: &str, cache: PathBuf) -> anyhow::Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            cache,
            client: reqwest::Client::builder().timeout(UPSTREAM_TIMEOUT).build()?,
            fetches: tokio::sync::Semaphore::new(UPSTREAM_FETCHES),
            misses: Default::default(),
        })
    }

    /// `rel` is relative to `HttpPatchAddr`, e.g. `rdb/res/1c/7/c6c1...`. With `md5`, the
    /// file is content-addressed: only a body with that md5 (decoded, or as sent) is taken,
    /// and only such a body is cached (atomically). Without it, the body is passed on but not
    /// kept: upstream is plain HTTP, and a cached file is served to every client from then on.
    async fn get(&self, rel: &str, md5: Option<&str>) -> Option<Vec<u8>> {
        if !upstream_path_ok(rel) {
            return None;
        }
        let cached = self.cache.join(rel);
        let matches = |raw: &[u8], data: &[u8]| md5.is_some_and(|h| hash_matches(raw, data, h));
        if md5.is_some()
            && let Ok(raw) = tokio::fs::read(&cached).await
        {
            let data = decode_ioz(raw.clone());
            if matches(&raw, &data) {
                return Some(data);
            }
            // (cached before bodies were checked, or damaged: not served, but kept beside it
            // for a look; a good copy from upstream then takes its place)
            let kept = cached.with_extension("unverified");
            warn!(%rel, kept = %kept.display(), "cached upstream file doesn't match its hash, not served");
            let _ = tokio::fs::rename(&cached, &kept).await;
        }
        if self.missed(rel) {
            return None;
        }
        let _permit = self.fetches.acquire().await.ok()?;
        // fetched by another request while this one waited
        if md5.is_some()
            && let Ok(raw) = tokio::fs::read(&cached).await
        {
            let data = decode_ioz(raw.clone());
            if matches(&raw, &data) {
                return Some(data);
            }
        }
        let Some(raw) = self.fetch(rel).await else {
            self.miss(rel);
            return None;
        };
        let data = decode_ioz(raw.clone());
        if md5.is_none() {
            return Some(data);
        }
        if !matches(&raw, &data) {
            warn!(%rel, "upstream file doesn't match its hash, refused");
            self.miss(rel);
            return None;
        }
        if let Some(parent) = cached.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        // through a temporary file: a crash leaves no truncated file to serve
        let tmp = cached.with_extension("part");
        if tokio::fs::write(&tmp, &data).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &cached).await;
        }
        Some(data)
    }

    /// The file's body from upstream, if it has it and it isn't too large.
    async fn fetch(&self, rel: &str) -> Option<Vec<u8>> {
        let url = format!("{}/{rel}", self.base);
        let mut resp = match self.client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                warn!(%url, status = %r.status(), "upstream miss");
                return None;
            }
            Err(e) => {
                warn!(%url, "upstream error: {e}");
                return None;
            }
        };
        if resp.content_length().is_some_and(|n| n > MAX_UPSTREAM_BYTES as u64) {
            warn!(%url, len = resp.content_length(), "upstream file too large, refused");
            return None;
        }
        let mut body = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_UPSTREAM_BYTES => body.extend_from_slice(&chunk),
                Ok(Some(_)) => {
                    warn!(%url, "upstream file too large, dropped");
                    return None;
                }
                Ok(None) => break,
                Err(e) => {
                    warn!(%url, "upstream error: {e}");
                    return None;
                }
            }
        }
        info!(%url, len = body.len(), "fetched from upstream");
        Some(body)
    }

    fn missed(&self, rel: &str) -> bool {
        let mut misses = self.misses.lock().unwrap();
        match misses.get(rel) {
            Some(t) if t.elapsed() < MISS_TTL => true,
            Some(_) => {
                misses.remove(rel);
                false
            }
            None => false,
        }
    }

    fn miss(&self, rel: &str) {
        let mut misses = self.misses.lock().unwrap();
        if misses.len() >= MAX_MISSES {
            misses.retain(|_, t| t.elapsed() < MISS_TTL);
            if misses.len() >= MAX_MISSES {
                misses.clear();
            }
        }
        misses.insert(rel.to_string(), std::time::Instant::now());
    }
}

/// Whether `rel` may be asked of upstream and cached under that name: segments of letters,
/// digits, `.`, `_` and `-`, none empty, `.` or `..`. (Anything else, `#`, `?` and `%`
/// included, could make upstream answer with a real file that gets cached under a new name
/// on every request.)
fn upstream_path_ok(rel: &str) -> bool {
    rel.len() <= 512
        && rel.split('/').all(|p| !p.is_empty() && p != "." && p != "..")
        && rel.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// How a `/patch/` path is asked of upstream: content-addressed ones (`rdb/res/<a>/<b>/<rest>`,
/// `rdb/full/<md5>`, `client/<a>/<b>`) in one spelling, lowercase and without the patch folder,
/// with the md5 their body must have; anything else as it is, with none.
fn upstream_key(path: &str) -> (String, Option<String>) {
    let lower = path.to_ascii_lowercase();
    let rel = lower.strip_prefix(&format!("{}/", PATCH_FOLDER.to_ascii_lowercase())).unwrap_or(&lower);
    let parts: Vec<&str> = rel.split('/').collect();
    let md5 = match parts[..] {
        ["rdb", "res", a, b, rest] if [a, b, rest].iter().all(|p| is_hex(p)) => Some(format!("{a}{b}{rest}")),
        ["rdb", "full", h] if is_hex(h) => Some(h.to_string()),
        ["client", a, b] if is_hex(a) && is_hex(b) => Some(format!("{a}{b}")),
        _ => None,
    };
    match md5 {
        Some(h) if h.len() == 32 => (rel.to_string(), Some(h)),
        _ => (path.to_string(), None),
    }
}

/// A hash part of a content-addressed path: hex digits only.
fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Largest decoded `IOz1` payload accepted (its header's size is a client-sent u32).
const MAX_IOZ_SIZE: usize = 256 << 20;

/// Funcom's patch server sends resources as `"IOz1" + u32 LE size + zlib`. The client's
/// on-demand loader expects them uncompressed (as stored in the local RDB, where the file name
/// is the md5 of the uncompressed data), so unwrap them here.
fn decode_ioz(data: Vec<u8>) -> Vec<u8> {
    use std::io::Read;
    if data.len() < 8 || &data[..4] != b"IOz1" {
        return data;
    }
    let size = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if size > MAX_IOZ_SIZE {
        warn!(size, "IOz1 payload too large, passing through");
        return data;
    }
    let mut out = Vec::with_capacity(size.min(data.len() * 4));
    match flate2::read::ZlibDecoder::new(&data[8..]).take(size as u64 + 1).read_to_end(&mut out) {
        Ok(_) if out.len() == size => out,
        r => {
            warn!(?r, expected = size, got = out.len(), "bad IOz1 payload, passing through");
            data
        }
    }
}

fn octets(data: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/octet-stream")], Body::from(data)).into_response()
}

/// Builds the stock patch state from `--client-dir`. `windows` is the Windows install as in
/// the manifest: its files (patched LMO.exe, `.orig` substitutions) are what the client file
/// list describes and serves.
pub fn build(cfg: &Config, windows: Option<&Tree>) -> StockState {
    let rdb = match &cfg.client_dir {
        Some(dir) => index_rdb(&dir.join("RDB")),
        None => HashMap::new(),
    };
    info!("indexed {} RDB resources", rdb.len());
    let download_list = cfg.client_dir.as_ref().and_then(|dir| {
        let xml = std::fs::read_to_string(dir.join("RDB/DownloadList-Platform.xml")).ok()?;
        Some(if cfg.no_filter_download_list { xml } else { filter_download_list(&xml, &rdb) })
    });
    let patch_info = match &download_list {
        Some(list) => {
            let md5 = hex_md5(list.as_bytes());
            PATCH_INFO_CLIENT
                .lines()
                .map(|l| match l.split_once('=') {
                    Some((k, _)) if k == PLATFORM_DOWNLOAD_LIST => format!("{k}={md5}"),
                    _ => l.to_string(),
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        None => PATCH_INFO_CLIENT.to_string(),
    };
    let mut full = HashMap::new();
    let mut client_files = HashMap::new();
    // Client files (LMO.exe etc.) as served, so a patched LMO.exe isn't "repaired" by the
    // patcher.
    let mut patch_version = PATCH_VERSION.to_string();
    let mut patch_info = patch_info;
    let source = |name: &str| -> Option<PathBuf> {
        match windows.and_then(|t| t.get_ci(name)) {
            Some((_, src)) => Some(src.path.clone()),
            None => cfg.client_dir.as_ref().map(|d| d.join(name)),
        }
    };
    if let Some((list, exe_md5, files)) = cfg.client_dir.as_deref().and_then(|d| rebuild_file_list(d, &source)) {
        let root = hex_md5(&list);
        info!(root_hash = %root, exe = %exe_md5, "client file list from served files");
        patch_version = format!("x{exe_md5}");
        patch_info = patch_info
            .lines()
            .map(|l| match l.split_once('=') {
                Some((k @ ("RootHash" | "RootHash-Win32"), _)) => format!("{k}={root}"),
                Some(("PatchVersion", _)) => format!("PatchVersion={patch_version}"),
                Some(("PatchVersion-Win32", _)) => format!("PatchVersion-Win32={exe_md5}"),
                _ => l.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        full.insert(root, list);
        client_files = files.into_iter().collect();
    }
    if let Some(list) = download_list {
        full.insert(hex_md5(list.as_bytes()), list.into_bytes());
    }
    if let Some(dir) = &cfg.client_dir {
        for f in ["RDB/DownloadList-Client.xml", "RDB/RDBHashIndex.bin"] {
            if let Ok(data) = std::fs::read(dir.join(f)) {
                full.insert(hex_md5(&data), data);
            }
        }
    }
    let local_config = local_config_xml(cfg, &patch_version, None);
    let mode_configs = mode_configs(cfg, &patch_version);
    StockState { rdb, patch_info, patch_version, full, client_files, local_config, mode_configs }
}

/// Placeholder until the first [`build`].
pub fn empty(cfg: &Config) -> StockState {
    StockState {
        rdb: HashMap::new(),
        patch_info: PATCH_INFO_CLIENT.to_string(),
        patch_version: PATCH_VERSION.to_string(),
        full: HashMap::new(),
        client_files: HashMap::new(),
        local_config: local_config_xml(cfg, PATCH_VERSION, None),
        mode_configs: mode_configs(cfg, PATCH_VERSION),
    }
}

fn mode_configs(cfg: &Config, patch_version: &str) -> std::collections::BTreeMap<String, String> {
    cfg.game_modes().iter().map(|m| (m.id.clone(), local_config_xml(cfg, patch_version, Some(m)))).collect()
}

/// The client's LocalConfig.xml; for game mode `mode`, its universe agent and its own control
/// path (`/control/mode/<mode>`), where the client's patcher finds this same file again.
pub fn local_config_xml(cfg: &Config, patch_version: &str, mode: Option<&lmoxide_patch::manifest::GameMode>) -> String {
    let http = cfg.public_http_addr();
    let universe = mode.map_or_else(|| cfg.universe_addr(), |m| m.universe_addr.clone());
    let control = mode.map_or_else(|| format!("{http}/control"), |m| format!("{http}/control/mode/{}", m.id));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Config>
  <Self>
    <ConfigKey>Universe/Client/</ConfigKey>
  </Self>
  <Universe>
    <Client>
      <ClientFileName>LegoDX9.exe</ClientFileName>
      <ClientFileNameDX11>Lego.exe</ClientFileNameDX11>
      <HttpPatchFolder>{PATCH_FOLDER}</HttpPatchFolder>
      <HttpPatchAddr>http://{http}/patch</HttpPatchAddr>
      <ControlHttpPatchAddr>{control}</ControlHttpPatchAddr>
      <LoginURL>http://{http}/auth/</LoginURL>
      <UniverseAddr>{universe}</UniverseAddr>
      <FunnelTrackerAddr>http://{http}/track</FunnelTrackerAddr>
      <PatchVersion>{patch_version}</PatchVersion>
      <ChatCompression>false</ChatCompression>
    </Client>
    <ResourceSources>HashedFileSystemSource,HTTPSource,FileSystemSource</ResourceSources>
  </Universe>
</Config>
"#
    )
}

pub async fn local_config(State(app): State<Arc<App>>, Path(folder): Path<String>) -> Response {
    info!(?folder, "LocalConfig.xml");
    ([(header::CONTENT_TYPE, "text/xml")], app.stock().local_config.clone()).into_response()
}

/// A game mode's LocalConfig.xml (the client's patcher, once that mode's file is installed).
pub async fn mode_local_config(State(app): State<Arc<App>>, Path((mode, folder)): Path<(String, String)>) -> Response {
    info!(?mode, ?folder, "LocalConfig.xml");
    match app.stock().mode_configs.get(&mode) {
        Some(xml) => ([(header::CONTENT_TYPE, "text/xml")], xml.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The rebuilt list, LMO.exe's md5, and every top-level file as `(md5, path)`.
type RebuiltFileList = (Vec<u8>, String, Vec<(String, PathBuf)>);

/// `FileList.bin` (the client file list, `RootHash` = its md5) with the client folder's top-level
/// files (LMO.exe, DLLs) rehashed from what is served (`source(name)`). Layout: "CFHL", u32 1,
/// u16 count, then entries: u8 type, u16 name length, name; directories (type 1) are followed
/// by u16 count and their entries, files (other types) by u32 size and md5[16]. Returns the
/// list, LMO.exe's md5 and every top-level file by md5, or `None` if the list can't be read.
/// Always served when available: after one patch run the local FileList.bin is already ours,
/// and falling back to the shipped RootHash would make the patcher restore the original files.
fn rebuild_file_list(
    dir: &std::path::Path,
    source: &dyn Fn(&str) -> Option<PathBuf>,
) -> Option<RebuiltFileList> {
    let mut list = std::fs::read(dir.join("FileList.bin")).ok()?;
    if list.get(..8)? != b"CFHL\x01\0\0\0" {
        return None;
    }
    let u16_at = |l: &[u8], at: usize| l.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    // Skips one entry (recursively for directories), returning the offset after it.
    fn skip(l: &[u8], at: usize) -> Option<usize> {
        let len = u16::from_le_bytes(l.get(at + 1..at + 3)?.try_into().ok()?) as usize;
        let after_name = at + 3 + len;
        if *l.get(at)? == 1 {
            let n = u16::from_le_bytes(l.get(after_name..after_name + 2)?.try_into().ok()?);
            (0..n).try_fold(after_name + 2, |at, _| skip(l, at))
        } else {
            Some(after_name + 20)
        }
    }
    let count = u16_at(&list, 8)?;
    let (mut at, mut exe_md5, mut files) = (10, None, Vec::new());
    for _ in 0..count {
        let next = skip(&list, at)?;
        if list[at] != 1 {
            let len = u16_at(&list, at + 1)?;
            let name = String::from_utf8(list[at + 3..at + 3 + len].to_vec()).ok()?;
            let (size_at, md5_at) = (at + 3 + len, at + 7 + len);
            // Top-level files only; never resolve anything outside the client dir.
            let plain = !name.is_empty() && name != ".." && !name.contains(['/', '\\', ':']);
            if plain
                && let Some(path) = source(&name)
                && let Ok(data) = std::fs::read(&path)
            {
                let md5 = hex_md5(&data);
                if name.eq_ignore_ascii_case("LMO.exe") {
                    exe_md5 = Some(md5.clone());
                }
                if hex::encode(&list[md5_at..md5_at + 16]) != md5 {
                    info!(%name, "client file differs from the shipped file list");
                    list[size_at..size_at + 4].copy_from_slice(&(data.len() as u32).to_le_bytes());
                    list[md5_at..md5_at + 16].copy_from_slice(&hex::decode(&md5).unwrap());
                }
                files.push((md5, path));
            }
        }
        at = next;
    }
    exe_md5.map(|m| (list, m, files))
}

pub async fn patch_info_client(State(app): State<Arc<App>>) -> String {
    app.stock().patch_info.clone()
}

pub async fn rdb_resource(
    State(app): State<Arc<App>>,
    Path((a, b, rest)): Path<(String, String, String)>,
) -> Response {
    if ![&a, &b, &rest].iter().all(|p| is_hex(p)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (a, b, rest) = (a.to_ascii_lowercase(), b.to_ascii_lowercase(), rest.to_ascii_lowercase());
    let hash = format!("{a}{b}{rest}");
    let found = app.stock().rdb.get(&hash).cloned();
    if let Some(p) = found {
        return send_file(p).await;
    }
    if let Some(u) = &app.upstream
        && let Some(data) = u.get(&format!("rdb/res/{a}/{b}/{rest}"), Some(&hash)).await
    {
        return octets(data);
    }
    warn!(%hash, "RDB resource not found");
    StatusCode::NOT_FOUND.into_response()
}

pub async fn full_file(State(app): State<Arc<App>>, Path(hash): Path<String>) -> Response {
    if !is_hex(&hash) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let hash = hash.to_ascii_lowercase();
    let found = app.stock().full.get(&hash.to_ascii_lowercase()).cloned();
    match found {
        Some(data) => {
            info!(%hash, len = data.len(), "serving content-addressed patch file");
            octets(data)
        }
        None => {
            if let Some(u) = &app.upstream
                && let Some(data) = u.get(&format!("rdb/full/{hash}"), Some(&hash)).await
            {
                return octets(data);
            }
            warn!(%hash, "content-addressed patch file not found");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

pub async fn patch_file(State(app): State<Arc<App>>, Path(path): Path<String>) -> Response {
    let Some(dir) = &app.cfg.client_dir else {
        warn!(?path, "patch request but no --client-dir");
        return StatusCode::NOT_FOUND.into_response();
    };
    // Requests may be prefixed with the patch folder; resolve case-insensitively.
    let rel = path.strip_prefix(&format!("{PATCH_FOLDER}/")).unwrap_or(&path);
    // client/<h[0:2]>/<h[2:]>: content-addressed client files, e.g. our rebuilt FileList.bin
    if let Some((a, b)) = rel.strip_prefix("client/").and_then(|h| h.split_once('/')) {
        let md5 = format!("{a}{b}").to_ascii_lowercase();
        let stock = app.stock();
        if let Some(data) = stock.full.get(&md5) {
            return octets(data.clone());
        }
        if let Some(p) = stock.client_files.get(&md5).cloned() {
            drop(stock);
            return send_file(p).await;
        }
    }
    if let Some(p) = resolve_ci(dir, rel) {
        if !servable(dir, &p, &app.exclude) {
            warn!(?path, "patch file excluded from the manifests, not served");
            return StatusCode::NOT_FOUND.into_response();
        }
        return send_file(p).await;
    }
    if let Some(u) = &app.upstream {
        // content-addressed paths are asked for in one spelling (lowercase, no patch folder)
        // and checked against their hash; anything else is passed on, never cached
        let (rel, md5) = upstream_key(&path);
        if let Some(data) = u.get(&rel, md5.as_deref()).await {
            return octets(data);
        }
    }
    warn!(?path, "patch file not found");
    StatusCode::NOT_FOUND.into_response()
}

pub async fn login_page(RawQuery(q): RawQuery) -> Response {
    debug!(query = q.unwrap_or_default(), "login page");
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], include_str!("../../../data/login.html"))
        .into_response()
}

/// The chat filter the client asks before sending a line (`ProjectChatServerInterface::SendMessage`;
/// the URL is patched into the executable, see `patching.rs`). The reply is flat JSON read by
/// `ParseChatFilterReply`, which doesn't decode escapes: result 0 = send `filtered`, 1/2 =
/// rejected. Nothing is filtered here.
pub async fn chat_filter(Query(q): Query<HashMap<String, String>>) -> Response {
    let text = q.get("chat_message").cloned().unwrap_or_default();
    // every chat line passes here, tells included: not its text, and only at debug
    debug!(from = q.get("from_char").map(String::as_str).unwrap_or(""), len = text.len(), "chat filter");
    let text = text.replace(['"', '\\'], "'");
    let body = format!(r#"{{"result":"0","filtered":"{text}","hash":"x"}}"#);
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// Languages Funcom made patcher banners in (`brickagain_<lang>.jpg` and others on its CDN).
const BANNER_LANGUAGES: &[&str] = &["en", "de", "fr", "es"];
/// The banner list without `--banner-dir`: `{base}` and `{lang}` as in a banner dir's
/// `bannerconfig.xml`.
const DEFAULT_BANNERS: &str = include_str!("../../../data/patcher-banners.xml");
/// Funcom's banners, still hosted (2026-11): `/banner/<file>` not in `--banner-dir` is fetched
/// from here once and kept in `<data-dir>/banner-cache/`, if it is one of [`FUNCOM_BANNER_NAMES`].
/// Over HTTPS, so nobody on the way can plant an image that the cache then serves to every patcher.
const FUNCOM_BANNERS: &str = "https://cdn.funcom.com/lego/patcherbanner/";
/// The banners on Funcom's CDN (data/patcher-banners.xml lists them): these in every one of
/// [`BANNER_LANGUAGES`] (`<name>_<lang>.jpg`)...
const FUNCOM_BANNERS_LOCALISED: &[&str] = &["welcome", "welcome2", "s14", "s15", "brickagain"];
/// ...and these in English only (`<name>_en.jpg`).
const FUNCOM_BANNERS_ENGLISH: &[&str] =
    &["thanksgiving", "stars", "firstpatch", "new_membership_rewards", "nonmember1", "nonmember_2", "member2", "member3"];
/// Largest banner fetched from Funcom (theirs are 0.15-1.2 MB).
const MAX_BANNER_BYTES: usize = 8 << 20;
/// Seconds per banner listed from `--banner-dir`'s images (live's `DisplayTime`).
const BANNER_SECONDS: u32 = 5;

/// The banners shown in the client's patcher window before "Play" (the URL is patched into the
/// executable, see `patching.rs`): `--banner-dir`'s, or `data/patcher-banners.xml`. The client sends
/// `subscription_id`, `subscription_flags`, `language` and `platform`; only the language
/// is used (what the flags meant for live's member/non-member lists isn't known).
pub async fn banner(State(app): State<Arc<App>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let get = |k: &str| q.get(k).map(String::as_str).unwrap_or("");
    let lang = banner_language(get("language"));
    info!(
        subscription_id = get("subscription_id"),
        subscription_flags = get("subscription_flags"),
        language = get("language"),
        platform = get("platform"),
        "patcher banners"
    );
    let base = format!("http://{}/banner/", app.cfg.public_http_addr());
    let xml = match &app.cfg.banner_dir {
        Some(dir) => match banner_list(dir, lang, &base) {
            Ok(xml) => xml,
            Err(e) => {
                warn!(dir = %dir.display(), "banner dir: {e}");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        },
        // the file's leading comment stays out
        None => fill_banner_config(&DEFAULT_BANNERS[DEFAULT_BANNERS.find("<Banners>").unwrap_or(0)..], &base, lang),
    };
    ([(header::CONTENT_TYPE, "text/xml")], xml).into_response()
}

/// A banner image (`/banner/<file>`): from `--banner-dir`, else one of Funcom's, from
/// `<data-dir>/banner-cache/` or fetched into it.
pub async fn banner_image(State(app): State<Arc<App>>, Path(file): Path<String>) -> Response {
    let Some(kind) = banner_image_type(&file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if file.starts_with('.') || !file.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c)) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let local = app.cfg.banner_dir.as_ref().map(|d| d.join(&file)).filter(|p| p.is_file());
    let path = match local {
        Some(p) => p,
        None => match funcom_banner(&app.cfg.data_dir.join("banner-cache"), &file).await {
            Some(p) => p,
            None => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    let mut resp = send_file(path).await;
    resp.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static(kind));
    resp
}

/// Whether `file` is one of Funcom's banners ([`FUNCOM_BANNERS_LOCALISED`],
/// [`FUNCOM_BANNERS_ENGLISH`]): only those are fetched, so a request for any other name costs no
/// request to the CDN.
fn is_funcom_banner(file: &str) -> bool {
    let Some((name, lang)) = file.strip_suffix(".jpg").and_then(|f| f.rsplit_once('_')) else { return false };
    (FUNCOM_BANNERS_LOCALISED.contains(&name) && BANNER_LANGUAGES.contains(&lang))
        || (FUNCOM_BANNERS_ENGLISH.contains(&name) && lang == "en")
}

/// How long a banner request waits for another one's fetch.
const BANNER_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a banner the CDN didn't give isn't asked for again.
const BANNER_MISS_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

static BANNER_MISSES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> = std::sync::LazyLock::new(Default::default);

/// Whether the CDN didn't give `file` within [`BANNER_MISS_TTL`]. (Only allowlisted names get
/// here, so the map stays small.)
fn banner_missed(file: &str) -> bool {
    BANNER_MISSES.lock().unwrap().get(file).is_some_and(|t| t.elapsed() < BANNER_MISS_TTL)
}

fn banner_miss(file: &str) {
    BANNER_MISSES.lock().unwrap().insert(file.to_string(), std::time::Instant::now());
}

/// Funcom's banner `file` in `cache`, fetched from its CDN the first time.
async fn funcom_banner(cache: &std::path::Path, file: &str) -> Option<PathBuf> {
    if !is_funcom_banner(file) {
        return None;
    }
    let path = cache.join(file);
    if path.is_file() {
        return Some(path);
    }
    // a banner the CDN didn't give lately isn't asked again (each request would otherwise
    // fetch, and wait for the others)
    if banner_missed(file) {
        return None;
    }
    // one fetch at a time, and a request doesn't wait long for it: banners are decoration
    static FETCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_one) = tokio::time::timeout(BANNER_WAIT, FETCHING.lock()).await else { return None };
    if path.is_file() {
        return Some(path);
    }
    if banner_missed(file) {
        return None;
    }
    let url = format!("{FUNCOM_BANNERS}{file}");
    let fetched = async {
        // (no redirects: the CDN answers directly, and one could lead off HTTPS)
        let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).redirect(reqwest::redirect::Policy::none()).build()?;
        let mut resp = client.get(&url).send().await?;
        let ok = resp.status().is_success()
            && resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|t| t.starts_with("image/"));
        if !ok {
            return Ok::<_, reqwest::Error>(None);
        }
        // read up to the limit, not whatever the answer holds
        let mut data = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if data.len() + chunk.len() > MAX_BANNER_BYTES {
                return Ok(None);
            }
            data.extend_from_slice(&chunk);
        }
        Ok(Some(data))
    };
    let data = match fetched.await {
        Ok(Some(data)) => data,
        Ok(_) => {
            warn!(%url, "no such banner on Funcom's CDN");
            banner_miss(file);
            return None;
        }
        Err(e) => {
            warn!(%url, "fetching banner: {e}");
            banner_miss(file);
            return None;
        }
    };
    let tmp = cache.join(format!(".{file}.tmp"));
    let saved = async {
        tokio::fs::create_dir_all(cache).await?;
        tokio::fs::write(&tmp, &data).await?;
        tokio::fs::rename(&tmp, &path).await
    };
    match saved.await {
        Ok(()) => {
            info!(%url, len = data.len(), "banner fetched from Funcom");
            Some(path)
        }
        Err(e) => {
            warn!(path = %path.display(), "caching banner: {e}");
            None
        }
    }
}

/// A banner list template with `{base}` (the `/banner/` URL) and `{lang}` filled in.
fn fill_banner_config(xml: &str, base: &str, lang: &str) -> String {
    xml.replace("{base}", base).replace("{lang}", lang)
}

/// The client's language if Funcom made banners in it, else English.
fn banner_language(lang: &str) -> &'static str {
    BANNER_LANGUAGES.iter().find(|l| l.eq_ignore_ascii_case(lang)).unwrap_or(&"en")
}

/// Content type of a banner image by extension (live's were all JPEG).
fn banner_image_type(file: &str) -> Option<&'static str> {
    let (_, ext) = file.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        _ => None,
    }
}

/// `--banner-dir`'s list for `lang`: `bannerconfig_<lang>.xml` or `bannerconfig.xml` with
/// `{base}` and `{lang}` filled in, else its images (see [`banner_images`]).
fn banner_list(dir: &std::path::Path, lang: &str, base: &str) -> std::io::Result<String> {
    for name in [format!("bannerconfig_{lang}.xml"), "bannerconfig.xml".to_string()] {
        match std::fs::read_to_string(dir.join(name)) {
            Ok(xml) => return Ok(fill_banner_config(&xml, base, lang)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && banner_image_type(name).is_some()
            && !name.starts_with('.')
            && entry.file_type()?.is_file()
        {
            files.push(name.to_string());
        }
    }
    files.sort();
    Ok(banner_xml(&banner_images(&files, lang).iter().map(|f| format!("{base}{f}")).collect::<Vec<_>>()))
}

/// The images shown for `lang`, in order: every `<name>.jpg`, and of `<name>_<language>.jpg`
/// the one in `lang`, or the English one when `lang`'s is missing.
fn banner_images<'a>(files: &'a [String], lang: &str) -> Vec<&'a str> {
    let split = |f: &'a str| {
        let (name, l) = f.rsplit_once('.')?.0.rsplit_once('_')?;
        BANNER_LANGUAGES.contains(&l).then_some((name, l))
    };
    files
        .iter()
        .map(String::as_str)
        .filter(|f| match split(f) {
            None => true,
            Some((name, l)) => l == lang || (l == "en" && !files.iter().any(|g| split(g) == Some((name, lang)))),
        })
        .collect()
}

/// A banner list as live wrote it.
fn banner_xml(images: &[String]) -> String {
    let mut xml = String::from("<Banners>\n");
    for url in images {
        let url = url.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
        xml += &format!("<Banner ImageURL=\"{url}\" TargetURL=\"\" DisplayTime=\"{BANNER_SECONDS}\"/>\n");
    }
    xml + "</Banners>\n"
}

pub async fn track(RawQuery(q): RawQuery) -> &'static str {
    debug!(query = q.unwrap_or_default(), "track");
    "OK"
}

pub async fn fallback(uri: Uri) -> StatusCode {
    warn!(%uri, "unhandled http request");
    StatusCode::NOT_FOUND
}

/// The native Linux client kit (`--client-kit`), for `curl … | tar xz` on other PCs.
pub async fn client_kit(State(app): State<Arc<App>>) -> Response {
    match &app.cfg.client_kit {
        Some(p) => send_file(p.clone()).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Streams a file (RDB resources are small, but client files reach 50+ MB).
async fn send_file(p: PathBuf) -> Response {
    match tokio::fs::File::open(&p).await {
        Ok(f) => {
            let len = f.metadata().await.map(|m| m.len()).ok();
            debug!(path = %p.display(), ?len, "serving");
            let mut resp = Response::builder().header(header::CONTENT_TYPE, "application/octet-stream");
            if let Some(len) = len {
                resp = resp.header(header::CONTENT_LENGTH, len);
            }
            resp.body(Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f, 64 * 1024)))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(e) => {
            warn!(path = %p.display(), "read failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Drops `<Hash>` entries for resources missing from the local RDB (the archived client is
/// incomplete), so the patcher doesn't fail trying to download them.
///
/// The client rejects the list unless the counters are consistent, so they're recomputed:
/// per `<ResourceList>`, `ResourceCount` = entries, `DownloadSize` = sum of `size`, and
/// `SubstanceCount` = entries of rdbtype 1010061; on `<DownloadList>`, `ResourceCount` and
/// `DownloadSize` count each unique hash once.
fn filter_download_list(xml: &str, rdb: &HashMap<String, PathBuf>) -> String {
    const SUBSTANCE_TYPE: &str = "1010061";
    struct Entry<'a> {
        line: &'a str,
        hash: String,
        size: u64,
        substance: bool,
    }
    fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
        let i = tag.find(&format!(" {name}=\""))? + name.len() + 3;
        Some(&tag[i..i + tag[i..].find('"')?])
    }
    fn set_attr(tag: &str, name: &str, value: u64) -> String {
        match attr(tag, name) {
            Some(old) => tag.replacen(&format!(" {name}=\"{old}\""), &format!(" {name}=\"{value}\""), 1),
            None => tag.to_string(),
        }
    }

    let mut root: Option<&str> = None;
    let mut lists: Vec<(&str, Vec<Entry>)> = Vec::new();
    let mut dropped = 0usize;
    for line in xml.lines() {
        let t = line.trim_start();
        if t.starts_with("<DownloadList ") {
            root = Some(line);
        } else if t.starts_with("<ResourceList ") {
            lists.push((line, Vec::new()));
        } else if t.starts_with("<Hash ") {
            let hash = t
                .split_once('>')
                .and_then(|(_, h)| h.split_once('<'))
                .map(|(h, _)| h.to_ascii_lowercase())
                .unwrap_or_default();
            if !rdb.contains_key(&hash) {
                dropped += 1;
                continue;
            }
            let entry = Entry {
                line,
                size: attr(t, "size").and_then(|v| v.parse().ok()).unwrap_or(0),
                substance: attr(t, "rdbtype") == Some(SUBSTANCE_TYPE),
                hash,
            };
            if let Some((_, entries)) = lists.last_mut() {
                entries.push(entry);
            }
        }
    }

    let mut unique: HashMap<&str, u64> = HashMap::new();
    let mut out = vec![r#"<?xml version="1.0" ?>"#.to_string()];
    let mut body = Vec::new();
    for (header, entries) in &lists {
        let size: u64 = entries.iter().map(|e| e.size).sum();
        let substances = entries.iter().filter(|e| e.substance).count() as u64;
        let h = set_attr(header, "DownloadSize", size);
        let h = set_attr(&h, "ResourceCount", entries.len() as u64);
        body.push(set_attr(&h, "SubstanceCount", substances));
        for e in entries {
            unique.insert(&e.hash, e.size);
            body.push(e.line.to_string());
        }
        body.push("\t</ResourceList>".to_string());
    }
    let root = root.unwrap_or(r#"<DownloadList DownloadSize="0" ResourceCount="0">"#);
    let root = set_attr(root, "DownloadSize", unique.values().sum());
    out.push(set_attr(&root, "ResourceCount", unique.len() as u64));
    out.extend(body);
    out.push("</DownloadList>".to_string());
    info!(kept = unique.len(), dropped, "filtered platform download list");
    out.join("\n") + "\n"
}

/// Whether a content-addressed body has md5 `h`: as sent (`raw`), IOz1-inflated (`data`), or
/// IOz2-unpacked (LZMA: the `client/` files are, and their names are their unpacked md5).
fn hash_matches(raw: &[u8], data: &[u8], h: &str) -> bool {
    hex_md5(data).eq_ignore_ascii_case(h) || hex_md5(raw).eq_ignore_ascii_case(h) || unpack_ioz2(raw).is_some_and(|d| hex_md5(&d).eq_ignore_ascii_case(h))
}

/// An `IOz2` body unpacked: `IOz2`, u32 size (LE), the 5 LZMA property bytes and the LZMA
/// stream. `None` if it isn't one, is too large, or doesn't unpack to its size.
fn unpack_ioz2(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 13 || &raw[..4] != b"IOz2" {
        return None;
    }
    let size = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
    if size > MAX_IOZ_SIZE {
        return None;
    }
    // the .lzma ("alone") header: the properties, then the size as a u64
    let mut alone = Vec::with_capacity(raw.len() + 4);
    alone.extend_from_slice(&raw[8..13]);
    alone.extend_from_slice(&(size as u64).to_le_bytes());
    alone.extend_from_slice(&raw[13..]);
    let mut out = Vec::with_capacity(size);
    let options = lzma_rs::decompress::Options { memlimit: Some(MAX_IOZ_SIZE + (64 << 20)), ..Default::default() };
    lzma_rs::lzma_decompress_with_options(&mut std::io::Cursor::new(alone), &mut out, &options).ok()?;
    (out.len() == size).then_some(out)
}

fn hex_md5(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    hex::encode(Md5::digest(data))
}

/// Resolves `rel` (slash-separated) under `root`, matching each component case-insensitively.
fn resolve_ci(root: &std::path::Path, rel: &str) -> Option<PathBuf> {
    let mut cur = root.to_path_buf();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        if part == ".." || part == "." || part.contains('\\') || part.contains(':') {
            return None;
        }
        let exact = cur.join(part);
        if exact.exists() {
            cur = exact;
            continue;
        }
        let found = std::fs::read_dir(&cur).ok()?.filter_map(|e| e.ok()).find(|e| {
            e.file_name().to_string_lossy().eq_ignore_ascii_case(part)
        })?;
        cur = found.path();
    }
    cur.is_file().then_some(cur)
}

/// Whether `file` (found under `root` by [`resolve_ci`]) may be served: not matched by the
/// manifests' `--exclude` patterns (logs, crash dumps, LocalConfig.xml, `.lmoxide/`), tested
/// with its real name as the manifests are.
fn servable(root: &std::path::Path, file: &std::path::Path, exclude: &globset::GlobSet) -> bool {
    let Ok(rel) = file.strip_prefix(root) else { return false };
    let rel = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
    !exclude.is_match(&rel)
}

/// Maps each `RDB/<type>/<HASH>.rdbres` file by its lower-case hash.
fn index_rdb(rdb: &std::path::Path) -> HashMap<String, PathBuf> {
    let mut out = HashMap::new();
    let Ok(types) = std::fs::read_dir(rdb) else { return out };
    for t in types.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()) {
        let Ok(files) = std::fs::read_dir(t.path()) else { continue };
        for f in files.filter_map(|e| e.ok()) {
            let p = f.path();
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                out.insert(stem.to_ascii_lowercase(), p);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn banner_misses_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let file = "welcome_en.jpg";
        assert!(is_funcom_banner(file));
        banner_miss(file);
        // not fetched again (no network here): answered at once from the miss
        let start = std::time::Instant::now();
        assert_eq!(funcom_banner(dir.path(), file).await, None);
        assert!(start.elapsed() < std::time::Duration::from_millis(500));
        BANNER_MISSES.lock().unwrap().remove(file);
    }

    /// Runs the chat filter for `text` with logging at `level` captured; gives the response body
    /// and the log.
    fn filter_logged(level: tracing::Level, text: &str) -> (String, String) {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Buf::default();
        let writer = log.clone();
        let sub = tracing_subscriber::fmt().with_max_level(level).with_ansi(false).with_writer(move || writer.clone()).finish();
        let q = HashMap::from([("chat_message".to_string(), text.to_string()), ("from_char".to_string(), "Grumpy Axe".to_string())]);
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let body = tracing::subscriber::with_default(sub, || {
            rt.block_on(async { axum::body::to_bytes(chat_filter(Query(q)).await.into_body(), usize::MAX).await.unwrap() })
        });
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        (String::from_utf8(body.to_vec()).unwrap(), log)
    }

    /// Chat lines (tells too) are passed through unfiltered, and their text is never logged:
    /// nothing at info, the sender and length only at debug.
    #[test]
    fn chat_filter_passes_text_and_logs_no_text() {
        let (body, log) = filter_logged(tracing::Level::INFO, "meet me at \"the\" spot");
        assert_eq!(body, r#"{"result":"0","filtered":"meet me at 'the' spot","hash":"x"}"#);
        assert_eq!(log, "");
        let (body, log) = filter_logged(tracing::Level::DEBUG, "secret tell text");
        assert_eq!(body, r#"{"result":"0","filtered":"secret tell text","hash":"x"}"#);
        assert!(log.contains("chat filter") && log.contains("Grumpy Axe") && log.contains("len=16"), "{log}");
        assert!(!log.contains("secret"), "{log}");
    }

    #[test]
    fn upstream_paths_are_plain() {
        for ok in ["rdb/res/1c/7/c6c1", "rdb/full/abc", "lmo_live/Data/Some_File-1.bin"] {
            assert!(upstream_path_ok(ok), "{ok}");
        }
        for bad in ["abc#x", "abc?x", "ABC%2e", "a\\b", "a\0b", "a/../b", "a/./b", "a//b", "/a", "a/", "", "a b"] {
            assert!(!upstream_path_ok(bad), "{bad:?}");
        }
        assert!(is_hex("C6c1") && !is_hex("c6c1#x") && !is_hex("") && !is_hex(&"a".repeat(65)));
    }

    #[tokio::test]
    async fn upstream_refuses_odd_paths_before_the_cache_and_the_network() {
        let dir = tempfile::tempdir().unwrap();
        // nothing listens on port 9
        let u = Upstream::new("http://127.0.0.1:9", dir.path().to_path_buf()).unwrap();
        std::fs::create_dir_all(dir.path().join("rdb")).unwrap();
        std::fs::write(dir.path().join("rdb/ok"), b"cached").unwrap();
        std::fs::write(dir.path().join("rdb/ok#x"), b"cached").unwrap();
        let ok = hex_md5(b"cached");
        std::fs::create_dir_all(dir.path().join("rdb/full")).unwrap();
        std::fs::write(dir.path().join(format!("rdb/full/{ok}")), b"cached").unwrap();
        assert_eq!(u.get(&format!("rdb/full/{ok}"), Some(&ok)).await.as_deref(), Some(&b"cached"[..]));
        assert_eq!(u.get("rdb/ok#x", None).await, None);
        // a cached file that isn't what its name says isn't served (and the miss is asked once)
        assert_eq!(u.get("rdb/ok", Some(&hex_md5(b"other"))).await, None);
        assert!(!dir.path().join("rdb/ok").exists() && dir.path().join("rdb/ok.unverified").exists(), "kept beside it");
        // a miss is remembered: not asked again
        assert_eq!(u.get("rdb/missing", None).await, None);
        assert!(u.missed("rdb/missing"));
        assert!(!dir.path().join("rdb/missing").exists());
    }

    /// A working upstream is still used: a file it has is fetched once, cached and served from
    /// the cache after; one it lacks is asked once per MISS_TTL.
    #[tokio::test]
    async fn upstream_files_are_fetched_and_cached() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let upstream = axum::Router::new().route(
            "/rdb/full/{hash}",
            axum::routing::get(move |Path(hash): Path<String>| {
                h.fetch_add(1, Ordering::SeqCst);
                async move {
                    if hash == hex_md5(b"from upstream") {
                        (StatusCode::OK, b"from upstream".to_vec())
                    } else if hash == "0123456789abcdef0123456789abcdef" {
                        // not what was asked for (an on-path attacker's, or damaged)
                        (StatusCode::OK, b"something else".to_vec())
                    } else {
                        (StatusCode::NOT_FOUND, Vec::new())
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let u = Upstream::new(&format!("http://{addr}/"), dir.path().to_path_buf()).unwrap();
        let good = hex_md5(b"from upstream");
        for _ in 0..2 {
            assert_eq!(u.get(&format!("rdb/full/{good}"), Some(&good)).await.as_deref(), Some(&b"from upstream"[..]));
        }
        assert_eq!(std::fs::read(dir.path().join(format!("rdb/full/{good}"))).unwrap(), b"from upstream");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "the second time from the cache");
        let bad = "0123456789abcdef0123456789abcdef";
        assert_eq!(u.get(&format!("rdb/full/{bad}"), Some(bad)).await, None, "a body that isn't its hash is refused");
        assert!(!dir.path().join(format!("rdb/full/{bad}")).exists(), "and not cached");
        for _ in 0..2 {
            assert_eq!(u.get("rdb/full/def", Some("def")).await, None);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3, "a miss isn't asked again");
    }

    /// The `client/` files are IOz2 (LZMA), named by their unpacked md5 (a real one from
    /// Funcom's CDN, client/19/38e712793b753e32ae8a3ca14cdf71).
    #[test]
    fn ioz2_bodies_match_their_unpacked_md5() {
        let raw = hex::decode(IOZ2_SAMPLE).unwrap();
        assert!(hash_matches(&raw, &decode_ioz(raw.clone()), "1938e712793b753e32ae8a3ca14cdf71"));
        assert!(!hash_matches(&raw, &raw, "0123456789abcdef0123456789abcdef"));
        let mut bad = raw.clone();
        bad[20] ^= 0xff; // (inside the LZMA stream)
        assert!(!hash_matches(&bad, &bad, "1938e712793b753e32ae8a3ca14cdf71"));
    }

    const IOZ2_SAMPLE: &str = "494f7a32380000005d001000000001003897593b417589f267e0a18a134248397dbffffef59000";

    #[test]
    fn content_addressed_paths_have_one_spelling() {
        let h = "c6c1".to_string() + &"0".repeat(25);
        assert_eq!(upstream_key(&format!("lmo_live/RDB/res/1C/7/{}", h.to_uppercase())), (format!("rdb/res/1c/7/{h}"), Some(format!("1c7{h}"))));
        assert_eq!(upstream_key(&format!("rdb/full/{}", "A".repeat(32))), (format!("rdb/full/{}", "a".repeat(32)), Some("a".repeat(32))));
        assert_eq!(upstream_key("lmo_live/Data/x.bin"), ("lmo_live/Data/x.bin".to_string(), None));
        // not an md5: not content-addressed
        assert_eq!(upstream_key("rdb/full/abc").1, None);
    }

    #[test]
    fn ioz1_size_is_capped() {
        let mut packed = b"IOz1".to_vec();
        packed.extend_from_slice(&u32::MAX.to_le_bytes());
        packed.extend_from_slice(b"junk");
        assert_eq!(decode_ioz(packed.clone()), packed);
    }

    #[test]
    fn ioz1_roundtrip() {
        use std::io::Write;
        let raw = b"hello hello hello hello".to_vec();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw).unwrap();
        let mut packed = b"IOz1".to_vec();
        packed.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        packed.extend_from_slice(&z.finish().unwrap());
        assert_eq!(decode_ioz(packed), raw);
        assert_eq!(decode_ioz(b"plain".to_vec()), b"plain");
    }

    #[test]
    fn filter_recomputes_counts() {
        let xml = r#"<?xml version="1.0" ?>
<DownloadList DownloadSize="6" Name="X" ResourceCount="3">
	<ResourceList DownloadSize="6" Order="0" ResourceCount="3" SubstanceCount="1">
		<Hash rdbid="1" rdbtype="1010061" size="1">aa</Hash>
		<Hash rdbid="2" rdbtype="5" size="2">bb</Hash>
		<Hash rdbid="3" rdbtype="5" size="3">cc</Hash>
	</ResourceList>
</DownloadList>
"#;
        let unchanged: HashMap<String, PathBuf> =
            ["aa", "bb", "cc"].iter().map(|h| (h.to_string(), PathBuf::new())).collect();
        assert_eq!(filter_download_list(xml, &unchanged), xml);

        let partial: HashMap<String, PathBuf> =
            ["bb"].iter().map(|h| (h.to_string(), PathBuf::new())).collect();
        let out = filter_download_list(xml, &partial);
        assert!(out.contains(r#"<DownloadList DownloadSize="2" Name="X" ResourceCount="1">"#));
        assert!(out.contains(r#"DownloadSize="2" Order="0" ResourceCount="1" SubstanceCount="0""#));
        assert!(!out.contains(">aa<"));
    }

    #[test]
    fn banner_languages() {
        let files: Vec<String> =
            ["a_de.jpg", "a_en.jpg", "b_en.jpg", "c.jpg", "d_fr.jpg"].iter().map(|s| s.to_string()).collect();
        assert_eq!(banner_images(&files, "de"), ["a_de.jpg", "b_en.jpg", "c.jpg"]);
        assert_eq!(banner_images(&files, "en"), ["a_en.jpg", "b_en.jpg", "c.jpg"]);
        assert_eq!(banner_images(&files, "fr"), ["a_en.jpg", "b_en.jpg", "c.jpg", "d_fr.jpg"]);
        assert_eq!(banner_language("FR"), "fr");
        assert_eq!(banner_language("pl"), "en");
        assert_eq!(banner_language(""), "en");
    }

    #[test]
    fn banner_dir_lists() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["welcome_en.jpg", "welcome_de.jpg", "news & more.png", "notes.txt", ".hidden.jpg"] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        let base = "http://h:1/banner/";
        assert_eq!(
            banner_list(dir.path(), "de", base).unwrap(),
            concat!(
                "<Banners>\n",
                "<Banner ImageURL=\"http://h:1/banner/news &amp; more.png\" TargetURL=\"\" DisplayTime=\"5\"/>\n",
                "<Banner ImageURL=\"http://h:1/banner/welcome_de.jpg\" TargetURL=\"\" DisplayTime=\"5\"/>\n",
                "</Banners>\n"
            )
        );
        std::fs::write(dir.path().join("bannerconfig.xml"), "<Banners><Banner ImageURL=\"{base}x.jpg\"/></Banners>").unwrap();
        std::fs::write(dir.path().join("bannerconfig_fr.xml"), "fr").unwrap();
        assert_eq!(banner_list(dir.path(), "en", base).unwrap(), r#"<Banners><Banner ImageURL="http://h:1/banner/x.jpg"/></Banners>"#);
        assert_eq!(banner_list(dir.path(), "fr", base).unwrap(), "fr");
        assert_eq!(banner_image_type("A.JPG"), Some("image/jpeg"));
        assert_eq!(banner_image_type("bannerconfig.xml"), None);
    }

    #[test]
    fn default_banners() {
        let xml = fill_banner_config(DEFAULT_BANNERS, "http://h:1/banner/", "de");
        assert!(xml.contains(r#"<Banner ImageURL="http://h:1/banner/welcome_de.jpg" TargetURL="" DisplayTime="5"/>"#));
        assert!(xml.contains("http://h:1/banner/s14_de.jpg"));
        assert!(xml.contains("http://h:1/banner/s15_de.jpg"));
        assert!(!xml.contains('{'));
        assert!(DEFAULT_BANNERS.contains("\n<Banners>\n"));
    }

    #[test]
    fn excluded_files_are_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Data")).unwrap();
        std::fs::create_dir_all(root.join(".lmoxide")).unwrap();
        for f in ["ClientLog.txt", "Data/x.bin", "LocalConfig.xml", ".lmoxide/server-key", "crash.dmp"] {
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let exclude = crate::install::build_globset(&crate::DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        let served = |rel: &str| resolve_ci(root, rel).is_some_and(|p| servable(root, &p, &exclude));
        assert!(served("data/X.BIN"));
        for rel in ["ClientLog.txt", "clientlog.TXT", "localconfig.xml", ".lmoxide/server-key", ".LMOXIDE/Server-Key", "Crash.dmp"] {
            assert!(!served(rel), "{rel}");
        }
    }

    /// `/patch/` serves client files as before, but not those `--exclude` leaves out of the
    /// manifests (the defaults, or the operator's own list).
    #[tokio::test]
    async fn patch_route_refuses_excluded_files() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Data")).unwrap();
        for f in ["Data/x.bin", "ClientLog.txt", "LocalConfig.xml", "notes.secret"] {
            std::fs::write(root.join(f), f.as_bytes()).unwrap();
        }
        let status = |app: &Arc<App>, rel: &str| {
            let app = app.clone();
            let rel = rel.to_string();
            async move { patch_file(State(app), Path(rel)).await.status() }
        };
        let app = |extra: &[&str]| {
            let args = ["x", "--client-dir", root.to_str().unwrap()].into_iter().chain(extra.iter().copied());
            let cfg = Arc::new(Config::try_parse_from(args).unwrap());
            Arc::new(App::new(cfg, lmoxide_patch::manifest::generate_signing_key(), None))
        };
        let defaults = app(&[]);
        for ok in ["Data/x.bin", "lmo_live/data/X.BIN", "notes.secret"] {
            assert_eq!(status(&defaults, ok).await, StatusCode::OK, "{ok}");
        }
        for excluded in ["ClientLog.txt", "lmo_live/clientlog.txt", "LocalConfig.xml"] {
            assert_eq!(status(&defaults, excluded).await, StatusCode::NOT_FOUND, "{excluded}");
        }
        assert_eq!(status(&defaults, "Data/missing.bin").await, StatusCode::NOT_FOUND);
        // the operator's list replaces the defaults
        let own = app(&["--exclude", "*.secret"]);
        assert_eq!(status(&own, "notes.secret").await, StatusCode::NOT_FOUND);
        assert_eq!(status(&own, "ClientLog.txt").await, StatusCode::OK);
        assert_eq!(status(&own, "Data/x.bin").await, StatusCode::OK);
    }

    #[test]
    fn only_funcoms_banners_are_fetched() {
        for f in ["welcome_en.jpg", "welcome2_de.jpg", "s14_fr.jpg", "s15_es.jpg", "brickagain_de.jpg", "nonmember_2_en.jpg", "stars_en.jpg"] {
            assert!(is_funcom_banner(f), "{f}");
        }
        for f in ["random123.jpg", "welcome_it.jpg", "stars_de.jpg", "welcome_en.png", "welcome.jpg", "x_welcome_en.jpg", "_en.jpg"] {
            assert!(!is_funcom_banner(f), "{f}");
        }
        // every banner the default list names is one
        for lang in BANNER_LANGUAGES {
            let xml = fill_banner_config(DEFAULT_BANNERS, "", lang);
            for url in xml.split("ImageURL=\"").skip(1) {
                let file = &url[..url.find('"').unwrap()];
                assert!(is_funcom_banner(file), "{file}");
            }
        }
    }

    #[tokio::test]
    async fn other_names_are_not_fetched() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(funcom_banner(dir.path(), "random123.jpg").await, None);
        assert!(!dir.path().join("random123.jpg").exists());
    }

    #[test]
    fn resolve_ci_stays_inside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Data")).unwrap();
        std::fs::write(dir.path().join("Data/File.txt"), b"x").unwrap();
        assert_eq!(resolve_ci(dir.path(), "data/file.TXT"), Some(dir.path().join("Data/File.txt")));
        assert_eq!(resolve_ci(dir.path(), "Data/../Data/File.txt"), None);
        assert_eq!(resolve_ci(dir.path(), "Data"), None, "no directories");
    }
}
