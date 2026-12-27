use crate::settings::RenderOptions;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use effectcraft_keyframe::Value;
use effectcraft_project::props::{Node, PropGroup};
use effectcraft_project::render_queue::sequence_path;
use effectcraft_project::{Footage, FootageKind, ItemId, ItemKind, LayerSource, Project};
use effectcraft_time::{FrameRate, Tick};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn configure_cli(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = command;
}

fn project_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

const MAX_LINE: usize = 4096;
const MAX_FRAMES: i64 = 100_000;
const MAX_WORKERS: usize = 64;
const PROTOCOL_VERSION: u32 = 7;
const MAX_TRANSFER_FILE: u64 = 32 * 1024 * 1024 * 1024;
const MAX_TRANSFER_TOTAL: u64 = 256 * 1024 * 1024 * 1024;
const MAX_TRANSFER_FILES: usize = 20_000;
const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n";
const WORK_SHARE_INTERVAL: Duration = Duration::from_millis(750);
const MIN_WINDOW_BATCH: i64 = 8;

fn comp_frame_count(rate: FrameRate, duration: Tick) -> Result<i64, String> {
    if rate.num <= 0 || rate.den <= 0 || !rate.as_f64().is_finite() {
        return Err("잘못된 컴포지션 프레임 레이트입니다".into());
    }
    let first_after = rate.frame_at(duration);
    let total =
        if rate.tick_of(first_after) < duration { first_after.checked_add(1).ok_or("컴포지션 프레임 수가 너무 큽니다")? } else { first_after };
    if !(1..=MAX_FRAMES).contains(&total) {
        return Err(format!("컴포지션 길이는 1~{MAX_FRAMES}프레임이어야 합니다 (현재 {total}프레임)"));
    }
    Ok(total)
}

fn ceil_frame(rate: FrameRate, tick: Tick) -> i64 {
    let frame = rate.frame_at(tick);
    if rate.tick_of(frame) < tick { frame.saturating_add(1) } else { frame }
}

fn work_frame_range(rate: FrameRate, duration: Tick, work_area: (Tick, Tick), total: i64) -> (i64, i64) {
    let start = work_area.0.max(Tick::ZERO).min(duration);
    let end = work_area.1.max(Tick::ZERO).min(duration);
    if end <= start {
        return (0, total);
    }
    let first = ceil_frame(rate, start).clamp(0, total);
    let last = ceil_frame(rate, end).clamp(0, total);
    if first >= last { (0, total) } else { (first, last) }
}

#[derive(Clone)]
pub struct Config {
    pub engine: EngineVersion,
    pub project: PathBuf,
    pub cli: PathBuf,
    pub output: PathBuf,
    pub comp: String,
    pub address: String,
    pub token: String,
    pub gpu: bool,
    pub range_start: i64,
    pub range_end: i64,
    pub chunk_frames: i64,
    pub max_workers: usize,
    pub final_video: PathBuf,
    pub disabled_workers: Vec<String>,
    pub render: RenderOptions,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct EngineVersion {
    pub installed: String,
    pub latest: Option<String>,
}

/// Authenticated peers exchange version numbers only; installer URLs always come from official GitHub.
fn check_engine(config: &Config, peer: &EngineVersion, state: &Shared) -> Result<bool, String> {
    let latest = crate::effectcraft_update::latest_version(config.engine.latest.as_deref(), peer.latest.as_deref())?;
    let local_update = crate::effectcraft_update::requirement(&config.engine.installed, Some(&peer.installed), latest.as_deref())?;
    let peer_update = crate::effectcraft_update::requirement(&peer.installed, Some(&config.engine.installed), latest.as_deref())?;
    let compatible = local_update.is_none() && peer_update.is_none();
    if let Some(required) = local_update {
        let mut state = lock(state);
        if state.engine_update.as_ref().is_none_or(|old| !crate::effectcraft_update::higher(&old.target, &required.target).unwrap_or(false)) {
            state.engine_update = Some(required);
        }
    }
    Ok(compatible)
}

#[derive(Clone)]
pub struct Job {
    pub draft: bool,
    pub hash: String,
    pub comp: String,
    pub rate: FrameRate,
    pub total: i64,
    pub start: i64,
    pub end: i64,
    pub width: u32,
    pub height: u32,
    pub output: PathBuf,
    // Lets assembly retain the lock even when started from the UI.
    pub(crate) output_guard: std::sync::Weak<std::fs::File>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct CompInfo {
    pub name: String,
    pub frames: i64,
    pub rate: FrameRate,
    pub width: u32,
    pub height: u32,
    pub work_start: i64,
    pub work_end: i64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Manifest {
    #[serde(default)]
    draft: bool,
    hash: String,
    comp: String,
    fps_num: i64,
    fps_den: i64,
    frames: i64,
    width: u32,
    height: u32,
    #[serde(default)]
    start: i64,
    #[serde(default)]
    end: i64,
}

impl From<&Job> for Manifest {
    fn from(job: &Job) -> Self {
        Self {
            draft: job.draft,
            hash: job.hash.clone(),
            comp: job.comp.clone(),
            fps_num: job.rate.num,
            fps_den: job.rate.den,
            frames: job.total,
            width: job.width,
            height: job.height,
            start: job.start,
            end: job.end,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkStatus {
    Pending,
    Running,
    Done,
    Failed,
}

struct Chunk {
    start: i64,
    end: i64,
    status: ChunkStatus,
    attempts: u8,
    worker: String,
}

#[derive(Clone)]
pub struct WorkerInfo {
    pub id: u64,
    pub ip: String,
    pub label: String,
    pub enabled: bool,
    pub connected: bool,
    pub assigned: Option<(i64, i64)>,
    pub current_done: i64,
    pub completed_frames: i64,
    pub started: Option<Instant>,
    pub fps: f64,
    pub transferred_bytes: u64,
    pub transfer_seconds: f64,
    pub preview: Option<Preview>,
    pub ready: bool,
    pub profile: String,
}

// Workers always take from one shared queue. Split only unassigned work, so
// ownership and already running CLI processes remain unambiguous.
fn claim_chunk(s: &mut State, worker_id: u64, label: &str, options: &RenderOptions) -> Option<(i64, i64)> {
    let index = s.chunks.iter().enumerate().filter(|(_, c)| c.status == ChunkStatus::Pending).min_by_key(|(_, c)| c.start)?.0;
    let chunk = &s.chunks[index];
    let limit = s.stream_window.map_or(chunk.end, |(next, capacity)| (next + capacity).min(chunk.end));
    let mut size = limit - chunk.start;
    if size <= 0 {
        return None;
    }
    // Wait for the encoder to release a useful batch instead of launching a CLI
    // for a few frames at the far edge of the window. Always unblock its head.
    if (options.adaptive || options.automatic)
        && s.stream_window.is_some_and(|(next, _)| chunk.start > next)
        && chunk.end - chunk.start >= MIN_WINDOW_BATCH
        && size < MIN_WINDOW_BATCH
    {
        return None;
    }
    if options.adaptive || options.automatic {
        let fps = s.worker_info.get(&worker_id).map_or(0.0, |w| w.fps);
        if fps > 0.0 {
            size = size.min((fps * options.target_seconds as f64).ceil().max(1.0) as i64);
        } else if options.automatic {
            size = size.min(48);
        }
    }
    if options.adaptive || options.automatic || s.stream_window.is_some() {
        let window_end = s.stream_window.map_or(i64::MAX, |(next, capacity)| next + capacity);
        let pending = s.chunks.iter().filter(|c| c.status == ChunkStatus::Pending).map(|c| (c.end.min(window_end) - c.start).max(0)).sum::<i64>();
        let participants = s.worker_info.values().filter(|w| w.connected && w.enabled && w.assigned.is_none()).count().min(s.max_workers).max(1) as i64;
        size = size.min(((pending + participants - 1) / participants).max(1));
    }
    let chunk = &mut s.chunks[index];
    let original_end = chunk.end;
    chunk.end = chunk.start + size;
    chunk.status = ChunkStatus::Running;
    chunk.worker = label.to_owned();
    let range = (chunk.start, chunk.end);
    let attempts = chunk.attempts;
    if range.1 < original_end {
        s.chunks.push(Chunk { start: range.1, end: original_end, status: ChunkStatus::Pending, attempts, worker: String::new() });
    }
    if let Some(info) = s.worker_info.get_mut(&worker_id) {
        info.assigned = Some(range);
        info.current_done = 0;
        info.started = Some(Instant::now());
    }
    s.event("INFO", "scheduler", format!("{label}: 구간 {}–{} 배정 · {}프레임 · 이전 실패 {attempts}회", range.0, range.1, size));
    Some(range)
}

#[derive(Clone)]
pub struct Preview {
    pub frame: i64,
    pub jpeg: Arc<Vec<u8>>,
}

struct LocalWorker {
    peer: SocketAddr,
    frames: PathBuf,
}

#[derive(Default)]
pub struct State {
    pub engine_update: Option<crate::effectcraft_update::Requirement>,
    pub engine_mismatch: bool,
    pub queue_session: bool,
    pub remote_queue: bool,
    pub coordinator_active: bool,
    pub final_result: Option<Result<(), String>>,
    chunks: Vec<Chunk>,
    pub messages: Vec<String>,
    pub workers: usize,
    pub worker_info: BTreeMap<u64, WorkerInfo>,
    next_worker_id: u64,
    pub max_workers: usize,
    pub dispatch_enabled: bool,
    pub assembly_started: bool,
    pub stream_window: Option<(i64, i64)>,
    pub final_status: String,
    disabled_workers: Vec<String>,
    pub total: i64,
    pub output: PathBuf,
    bundle: Arc<OnceLock<Result<Arc<TransferBundle>, String>>>,
    local_worker: Option<LocalWorker>,
    pub local_progress: Option<(i64, i64, i64)>,
    pub local_started: Option<Instant>,
    pub worker_comp: Option<String>,
    pub log_path: Option<PathBuf>,
    log_error_reported: bool,
    pub local_preview: Option<Preview>,
    pub latest_preview: Option<Preview>,
    pub local_profile: String,
    pub started: Option<Instant>,
    pub finished_elapsed: Option<Duration>,
}

pub type Shared = Arc<Mutex<State>>;

fn append_log(path: &Path, message: &str) -> Result<(), String> {
    let parent = path.parent().ok_or("로그 폴더가 없습니다")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("로그 폴더 만들기: {e}"))?;
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 5_000_000) {
        let previous = path.with_extension("old.log");
        if previous.exists() {
            std::fs::remove_file(&previous).map_err(|e| format!("이전 로그 정리: {e}"))?;
        }
        std::fs::rename(path, previous).map_err(|e| format!("로그 교체: {e}"))?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).map_err(|e| format!("로그 열기: {e}"))?;
    writeln!(file, "{message}").map_err(|e| format!("로그 쓰기: {e}"))
}

impl State {
    pub fn with_log_path(path: Option<PathBuf>) -> Self {
        let mut state = Self { log_path: path, ..Self::default() };
        state.event(
            "INFO",
            "app",
            format!(
                "EffectCraft Farm {} 시작 · PID {} · {} · CPU {}개",
                env!("CARGO_PKG_VERSION"),
                std::process::id(),
                std::env::consts::OS,
                std::thread::available_parallelism().map_or(1, |n| n.get())
            ),
        );
        state
    }

    pub fn note(&mut self, message: impl Into<String>) {
        let message = message.into();
        let level = if message.contains("실패") || message.contains("오류") {
            "ERROR"
        } else if message.contains("재시도") || message.contains("끊") {
            "WARN"
        } else {
            "INFO"
        };
        self.event(level, "farm", message);
    }

    pub fn event(&mut self, level: &str, category: &str, message: impl Into<String>) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        // Keep one physical line per event, including untrusted CLI/peer text.
        let message = format!("[{}.{:03} UTC] [{level}] [{category}] {}", now.as_secs(), now.subsec_millis(), message.into().replace(['\r', '\n'], " "));
        if let Some(path) = &self.log_path
            && let Err(error) = append_log(path, &message)
            && !self.log_error_reported
        {
            self.log_error_reported = true;
            self.messages.push(format!("로그 파일 저장 실패: {error}"));
        }
        self.messages.push(message);
        if self.messages.len() > 2000 {
            self.messages.remove(0);
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message {
    Hello {
        token: String,
        name: String,
        #[serde(default)]
        protocol: u32,
        #[serde(default)]
        engine: EngineVersion,
    },
    Ready {
        comp: String,
        #[serde(default)]
        queue: bool,
        #[serde(default)]
        engine: EngineVersion,
    },
    EffectCraftUpdate {
        engine: EngineVersion,
    },
    Bundle {
        options: RenderOptions,
        comp: String,
        project_len: u64,
        project_sha256: String,
        file_count: usize,
        total: i64,
        fps_num: i64,
        fps_den: i64,
        width: u32,
        height: u32,
    },
    File {
        name: String,
        len: u64,
        sha256: String,
    },
    Frame {
        frame: i64,
        len: u64,
        sha256: String,
    },
    LocalFrame {
        frame: i64,
    },
    Progress {
        start: i64,
        end: i64,
        done: i64,
    },
    Continue {
        end: i64,
    },
    Preview {
        frame: i64,
        len: usize,
    },
    Request,
    Profile {
        detail: String,
    },
    Assign {
        start: i64,
        end: i64,
        fps_num: i64,
        fps_den: i64,
        comp: String,
    },
    Complete {
        start: i64,
        end: i64,
        ok: bool,
        detail: String,
    },
    Disconnect,
    Wait,
    Finished,
    Error {
        detail: String,
    },
}

fn lock(state: &Shared) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn log(state: &Shared, message: impl Into<String>) {
    let mut state = lock(state);
    state.note(message);
}

pub fn read_job(config: &Config) -> Result<Job, String> {
    read_job_impl(config, true)
}

fn read_job_without_preflight(config: &Config) -> Result<Job, String> {
    read_job_impl(config, false)
}

fn read_job_impl(config: &Config, preflight: bool) -> Result<Job, String> {
    if config.token.trim().len() < 8 {
        return Err("접속 암호는 8자 이상이어야 합니다".into());
    }
    if !config.cli.is_file() {
        return Err(format!("렌더 CLI 파일이 없습니다: {}", config.cli.display()));
    }
    let bytes = read_project_bytes(&config.project)?;
    let source = std::str::from_utf8(&bytes).map_err(|e| format!("프로젝트 문자 인코딩: {e}"))?;
    let project = Project::from_json(source).map_err(|e| format!("프로젝트 열기: {e}"))?;
    let matches: Vec<_> = project.comps().filter(|(id, _)| project.item(**id).is_some_and(|item| item.name == config.comp)).collect();
    let [(comp_id, comp)] = matches.as_slice() else {
        return Err(format!("컴포지션 이름이 없거나 중복됩니다: {}", config.comp));
    };
    let rate = comp.frame_rate;
    let total = comp_frame_count(rate, comp.duration)?;
    let start = config.range_start;
    let end = if config.range_end == 0 { total } else { config.range_end };
    if start < 0 || end <= start || end > total {
        return Err(format!("렌더 범위는 0 이상 {total} 이하이며 시작 < 끝이어야 합니다"));
    }
    if preflight {
        preflight_resources(&project, **comp_id, &config.project)?;
    }
    Ok(Job {
        draft: config.render.draft,
        hash: project_hash(&bytes),
        comp: config.comp.clone(),
        rate,
        total,
        start,
        end,
        width: comp.width,
        height: comp.height,
        output: config.output.clone(),
        output_guard: Default::default(),
    })
}

pub fn list_compositions(path: &Path) -> Result<Vec<CompInfo>, String> {
    let bytes = read_project_bytes(path)?;
    let source = std::str::from_utf8(&bytes).map_err(|e| format!("프로젝트 문자 인코딩: {e}"))?;
    let project = Project::from_json(source).map_err(|e| format!("프로젝트 열기: {e}"))?;
    let mut comps = project
        .comps()
        .filter_map(|(id, comp)| {
            let name = project.item(*id)?.name.clone();
            let rate = comp.frame_rate;
            let frames = comp_frame_count(rate, comp.duration).unwrap_or(0);
            let (work_start, work_end) = if frames > 0 { work_frame_range(rate, comp.duration, comp.work_area, frames) } else { (0, 0) };
            Some(CompInfo { name, frames, rate, width: comp.width, height: comp.height, work_start, work_end })
        })
        .collect::<Vec<_>>();
    comps.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(comps)
}

fn read_project_bytes(path: &Path) -> Result<Vec<u8>, String> {
    if std::fs::metadata(path).map_err(|e| format!("프로젝트 정보 읽기: {e}"))?.len() > 100_000_000 {
        return Err("프로젝트가 100MB 제한을 넘습니다".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("프로젝트 읽기: {e}"))?;
    if bytes.len() > 100_000_000 {
        return Err("프로젝트가 100MB 제한을 넘습니다".into());
    }
    Ok(bytes)
}

/// Check files and fonts used by the selected comp before any frame is assigned.
fn preflight_resources(project: &Project, root: ItemId, project_path: &Path) -> Result<(), String> {
    let project_path = std::path::absolute(project_path).map_err(|e| format!("프로젝트 경로 확인: {e}"))?;
    let mut seen = BTreeSet::new();
    let mut pending = vec![(root, 0_usize)];
    let mut missing = BTreeSet::new();
    while let Some((id, depth)) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        if depth > 64 {
            return Err("컴포지션 중첩이 64단계를 넘습니다".into());
        }
        let Some(item) = project.item(id) else {
            return Err(format!("프로젝트의 참조 항목을 찾을 수 없습니다: {}", id.0));
        };
        match &item.kind {
            ItemKind::Comp(comp) => {
                if let Some(proxy) = item.proxy.as_ref().filter(|p| p.enabled) {
                    check_footage(&proxy.footage, &project_path, &mut missing);
                }
                for layer in &comp.layers {
                    collect_fonts(&layer.props, &mut missing)?;
                    if let Some(source) = layer.source.item() {
                        pending.push((source, depth + 1));
                    }
                }
            }
            ItemKind::Footage(footage) => {
                check_footage(footage, &project_path, &mut missing);
                if let Some(proxy) = item.proxy.as_ref().filter(|p| p.enabled) {
                    check_footage(&proxy.footage, &project_path, &mut missing);
                }
            }
            ItemKind::Folder | ItemKind::Solid(_) => {}
        }
        if missing.len() > 1000 {
            return Err("누락된 미디어 또는 글꼴이 1,000개를 넘습니다".into());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        let details = missing.iter().take(20).cloned().collect::<Vec<_>>().join("\n");
        let more = if missing.len() > 20 { format!("\n외 {}개", missing.len() - 20) } else { String::new() };
        Err(format!("이 PC에서 렌더에 필요한 리소스 {}개를 찾지 못했습니다:\n{details}{more}", missing.len()))
    }
}

fn check_footage(footage: &Footage, project_path: &Path, missing: &mut BTreeSet<String>) {
    if footage.kind == FootageKind::Data && footage.data.is_some() {
        return;
    }
    if footage.path.is_empty() && footage.sequence.is_empty() && footage.data.is_none() {
        missing.insert("미디어 경로가 비어 있음".into());
    }
    for stored in std::iter::once(&footage.path).chain(&footage.sequence).filter(|path| !path.is_empty()) {
        let document = project_path.to_string_lossy();
        match craft_docpath::resolve(stored, Some(Path::new(document.as_ref()))) {
            Ok(path) if path.is_file() => {}
            Ok(path) => {
                missing.insert(format!("미디어: {} ({})", stored, path.display()));
            }
            Err(reason) => {
                missing.insert(format!("미디어 경로: {stored} ({reason})"));
            }
        }
    }
}

fn collect_fonts(root: &PropGroup, missing: &mut BTreeSet<String>) -> Result<(), String> {
    let mut pending = vec![(root, 0_usize)];
    while let Some((group, depth)) = pending.pop() {
        if depth > 64 {
            return Err("속성 그룹 중첩이 64단계를 넘습니다".into());
        }
        for node in &group.children {
            match node {
                Node::Group(child) => pending.push((child, depth + 1)),
                Node::Prop(prop) => {
                    for value in std::iter::once(&prop.value).chain(prop.keys.iter().map(|key| &key.value)) {
                        if let Value::Text(doc) = value {
                            check_font(&doc.font, &doc.style, missing);
                            for run in &doc.runs {
                                check_font(&run.style.font, &run.style.style, missing);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn check_font(family: &str, style: &str, missing: &mut BTreeSet<String>) {
    if effectcraft_text::fonts::resolve(family, style).missing {
        missing.insert(format!("글꼴: {family} / {style}"));
    }
}

struct TransferFile {
    name: String,
    source: PathBuf,
    len: u64,
    sha256: String,
}

struct TransferBundle {
    project: Vec<u8>,
    project_sha256: String,
    files: Vec<TransferFile>,
}

#[derive(Default)]
struct BundleBuilder {
    files: Vec<TransferFile>,
    names: BTreeMap<PathBuf, String>,
    bytes: u64,
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("파일 열기 {}: {e}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buf = [0_u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("파일 읽기 {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

impl BundleBuilder {
    fn add(&mut self, source: PathBuf, folder: &str) -> Result<String, String> {
        let source = std::fs::canonicalize(&source).map_err(|e| format!("소스 경로 {}: {e}", source.display()))?;
        if let Some(name) = self.names.get(&source) {
            return Ok(name.clone());
        }
        if self.files.len() >= MAX_TRANSFER_FILES {
            return Err("전송할 파일이 20,000개를 넘습니다".into());
        }
        let len = std::fs::metadata(&source).map_err(|e| format!("소스 정보 {}: {e}", source.display()))?.len();
        self.bytes = self.bytes.checked_add(len).ok_or("전송 크기가 너무 큽니다")?;
        if len > MAX_TRANSFER_FILE || self.bytes > MAX_TRANSFER_TOTAL {
            return Err("소스 파일 또는 전송 합계가 크기 제한을 넘습니다".into());
        }
        let extension = source
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.len() <= 12 && e.bytes().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("bin");
        let name = format!("{folder}/asset_{:06}.{extension}", self.files.len());
        let sha256 = file_sha256(&source)?;
        self.files.push(TransferFile { name: name.clone(), source: source.clone(), len, sha256 });
        self.names.insert(source, name.clone());
        Ok(name)
    }
}

fn selected_items(project: &Project, root: ItemId) -> Result<Vec<ItemId>, String> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![(root, 0_usize)];
    while let Some((id, depth)) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        if depth > 64 || seen.len() > MAX_TRANSFER_FILES {
            return Err("프로젝트 참조가 너무 깊거나 많습니다".into());
        }
        let item = project.item(id).ok_or_else(|| format!("참조 항목 {}가 없습니다", id.0))?;
        if let ItemKind::Comp(comp) = &item.kind {
            for layer in &comp.layers {
                if let Some(source) = layer.source.item() {
                    pending.push((source, depth + 1));
                }
            }
        }
    }
    Ok(seen.into_iter().collect())
}

fn rewrite_footage(footage: &mut Footage, project_path: &Path, builder: &mut BundleBuilder) -> Result<(), String> {
    if footage.kind == FootageKind::Data && footage.data.is_some() {
        return Ok(());
    }
    for stored in std::iter::once(&mut footage.path).chain(footage.sequence.iter_mut()) {
        if stored.is_empty() {
            continue;
        }
        let source = craft_docpath::resolve(stored, Some(project_path)).map_err(|e| format!("미디어 경로 {stored}: {e}"))?;
        *stored = builder.add(source, "media")?;
    }
    Ok(())
}

fn add_fonts(root: &PropGroup, builder: &mut BundleBuilder) -> Result<(), String> {
    let mut pending = vec![(root, 0_usize)];
    while let Some((group, depth)) = pending.pop() {
        if depth > 64 {
            return Err("속성 그룹 중첩이 너무 깊습니다".into());
        }
        for node in &group.children {
            match node {
                Node::Group(child) => pending.push((child, depth + 1)),
                Node::Prop(prop) => {
                    for value in std::iter::once(&prop.value).chain(prop.keys.iter().map(|key| &key.value)) {
                        if let Value::Text(doc) = value {
                            for (family, style) in
                                std::iter::once((&doc.font, &doc.style)).chain(doc.runs.iter().map(|run| (&run.style.font, &run.style.style)))
                            {
                                let resolved = effectcraft_text::fonts::resolve(family, style);
                                if resolved.missing {
                                    return Err(format!("호스트 글꼴을 찾을 수 없습니다: {family} / {style}"));
                                }
                                if let effectcraft_text::fonts::FaceData::File(path) = &effectcraft_text::fonts::face(resolved.face).info.data {
                                    builder.add(path.clone(), "fonts")?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn checked_project_bytes(config: &Config, job: &Job) -> Result<Vec<u8>, String> {
    let bytes = read_project_bytes(&config.project)?;
    if project_hash(&bytes) != job.hash {
        return Err("렌더링 중 원본 프로젝트 파일이 변경됐습니다".into());
    }
    Ok(bytes)
}

fn build_bundle(config: &Config, job: &Job) -> Result<TransferBundle, String> {
    let bytes = checked_project_bytes(config, job)?;
    let source = std::str::from_utf8(&bytes).map_err(|e| format!("프로젝트 문자 인코딩: {e}"))?;
    let mut project = Project::from_json(source).map_err(|e| format!("프로젝트 열기: {e}"))?;
    let root = project.comps().find_map(|(id, _)| project.item(*id).filter(|item| item.name == job.comp).map(|_| *id)).ok_or("컴포지션을 찾지 못했습니다")?;
    let ids = selected_items(&project, root)?;
    let project_path = std::fs::canonicalize(&config.project).map_err(|e| format!("프로젝트 경로 확인: {e}"))?;
    let mut builder = BundleBuilder::default();
    for id in ids {
        let item = project.item_mut(id).ok_or("참조 항목이 사라졌습니다")?;
        if let ItemKind::Comp(comp) = &item.kind {
            for layer in &comp.layers {
                add_fonts(&layer.props, &mut builder)?;
            }
        }
        if let ItemKind::Footage(footage) = &mut item.kind {
            rewrite_footage(footage, &project_path, &mut builder)?;
        }
        if let Some(proxy) = item.proxy.as_mut().filter(|proxy| proxy.enabled) {
            rewrite_footage(&mut proxy.footage, &project_path, &mut builder)?;
        }
    }
    let project = project.to_file_json().map_err(|e| format!("전송용 프로젝트 생성: {e}"))?.into_bytes();
    if project.len() > 100_000_000 {
        return Err("전송용 프로젝트가 100MB를 넘습니다".into());
    }
    Ok(TransferBundle { project_sha256: project_hash(&project), project, files: builder.files })
}

fn managed_output(project: &Path, manifest: &Manifest) -> Result<PathBuf, String> {
    let directory = project.parent().ok_or("프로젝트 폴더를 찾을 수 없습니다")?;
    let name = project.file_name().ok_or("프로젝트 파일 이름을 찾을 수 없습니다")?;
    let job = serde_json::to_vec(manifest).map_err(|error| error.to_string())?;
    Ok(directory.join(".effectcraft-farm").join("frames").join(project_hash(name.as_encoded_bytes())).join(project_hash(&job)))
}

fn lock_output(output: &Path) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(output).map_err(|error| format!("프레임 저장 폴더 만들기 ({}): {error}", output.display()))?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // An exclusive handle prevents a second host from opening a lock marked for deletion.
        options.share_mode(0).custom_flags(0x0400_0000); // FILE_FLAG_DELETE_ON_CLOSE
    }
    let guard = options.open(output.join("render.lock")).map_err(|error| format!("프레임 폴더 잠금 파일 열기: {error}"))?;
    guard.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => "동일한 렌더 작업의 프레임 폴더를 다른 호스트가 사용 중입니다".into(),
        std::fs::TryLockError::Error(error) => format!("프레임 폴더 잠금: {error}"),
    })?;
    Ok(guard)
}

fn read_manifest(path: &Path) -> Result<Option<Manifest>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("작업 정보 읽기: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(128_001).read_to_end(&mut bytes).map_err(|error| format!("작업 정보 읽기: {error}"))?;
    if bytes.len() > 128_000 {
        return Err("작업 정보 파일이 너무 큽니다".into());
    }
    let mut manifest: Manifest = serde_json::from_slice(&bytes).map_err(|error| format!("작업 정보 파일 오류: {error}"))?;
    if manifest.end == 0 {
        manifest.end = manifest.frames;
    }
    Ok(Some(manifest))
}

fn prepare_output(job: &Job) -> Result<(), String> {
    let path = job.output.join("effectcraft-farm.json");
    let expected = Manifest::from(job);
    if let Some(existing) = read_manifest(&path)? {
        if existing != expected {
            return Err("프레임 저장 폴더에 다른 렌더 작업의 결과가 있습니다".into());
        }
        return clean_frame_files(job, false);
    }
    for entry in std::fs::read_dir(&job.output).map_err(|error| format!("출력 폴더 읽기: {error}"))? {
        let entry = entry.map_err(|error| format!("출력 폴더 항목 읽기: {error}"))?;
        if entry.file_name().to_string_lossy().starts_with("frame_") {
            return Err("프레임 저장 폴더에 작업 정보 없는 기존 frame_ 파일이 있습니다".into());
        }
    }
    let bytes = serde_json::to_vec_pretty(&expected).map_err(|error| error.to_string())?;
    let temporary = path.with_extension("json.partial");
    std::fs::write(&temporary, bytes).map_err(|error| format!("작업 정보 저장: {error}"))?;
    std::fs::rename(&temporary, &path).map_err(|error| format!("작업 정보 확정: {error}"))
}

fn clean_frame_files(job: &Job, completed: bool) -> Result<(), String> {
    for entry in std::fs::read_dir(&job.output).map_err(|e| format!("프레임 폴더 읽기: {e}"))? {
        let entry = entry.map_err(|e| format!("프레임 폴더 항목 읽기: {e}"))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let frame_file = name.strip_prefix("frame_").is_some_and(|rest| {
            let (number, suffix) = rest.split_once('.').unwrap_or_default();
            number.len() >= 5
                && number.bytes().all(|b| b.is_ascii_digit())
                && ((completed && suffix == "png")
                    || suffix
                        .strip_prefix("worker_")
                        .and_then(|s| s.strip_suffix(".partial"))
                        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())))
        });
        let cli_log = name
            .strip_prefix("cli_")
            .and_then(|s| s.strip_suffix(".stderr"))
            .and_then(|s| s.split_once('_'))
            .is_some_and(|(start, end)| start.parse::<i64>().is_ok() && end.parse::<i64>().is_ok());
        if (frame_file || cli_log || name == "effectcraft-farm.json.partial") && !entry.file_type().map_err(|e| format!("임시 파일 확인: {e}"))?.is_dir()
        {
            std::fs::remove_file(entry.path()).map_err(|e| format!("임시 파일 삭제 {}: {e}", entry.path().display()))?;
        }
    }
    if completed {
        std::fs::remove_file(job.output.join("effectcraft-farm.json")).map_err(|e| format!("프레임 작업 정보 삭제: {e}"))?;
    }
    Ok(())
}

fn frame_path(output: &Path, frame: i64) -> PathBuf {
    PathBuf::from(sequence_path(&output.join("frame_[#####].png").to_string_lossy(), frame))
}

fn valid_png(path: &Path) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut header = [0u8; 8];
    if file.read_exact(&mut header).is_err() || header != PNG_HEADER {
        return false;
    }
    if file.seek(SeekFrom::End(-12)).is_err() {
        return false;
    }
    let mut trailer = [0u8; 12];
    file.read_exact(&mut trailer).is_ok() && trailer.get(4..8) == Some(b"IEND".as_slice())
}

fn chunk_complete(output: &Path, start: i64, end: i64) -> bool {
    (start..end).all(|frame| valid_png(&frame_path(output, frame)))
}

fn partition_frames(output: &Path, start: i64, end: i64, size: i64, mut progress: impl FnMut(i64) -> bool) -> Result<Vec<Chunk>, String> {
    let mut chunks: Vec<Chunk> = Vec::new();
    for frame in start..end {
        if (frame - start) % 64 == 0 && !progress(frame - start) {
            return Err("호스트 준비가 취소되었습니다".into());
        }
        let status = if valid_png(&frame_path(output, frame)) { ChunkStatus::Done } else { ChunkStatus::Pending };
        if let Some(last) = chunks.last_mut()
            && last.status == status
            && frame - last.start < size
        {
            last.end = frame + 1;
        } else {
            chunks.push(Chunk { start: frame, end: frame + 1, status, attempts: 0, worker: String::new() });
        }
    }
    if !progress(end - start) {
        return Err("호스트 준비가 취소되었습니다".into());
    }
    Ok(chunks)
}

// Only frames validated and published to the host's frame directory may be retained.
fn retain_received_prefix(s: &mut State, start: i64, end: i64, received: i64) {
    if received <= 0 {
        return;
    }
    if let Some(chunk) = s.chunks.iter_mut().find(|c| c.start == start && c.end == end) {
        if received == end - start {
            chunk.status = ChunkStatus::Done;
            return;
        }
        chunk.start = start + received;
        s.chunks.push(Chunk { start, end: start + received, status: ChunkStatus::Done, attempts: 0, worker: String::new() });
        s.event("INFO", "recovery", format!("{start}–{} 검증된 프레임 보존 · 나머지만 재시도", start + received));
    }
}

fn make_preview(path: &Path, frame: i64) -> Result<Preview, String> {
    let mut reader = image::ImageReader::open(path).map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|e| e.to_string())?.thumbnail(480, 270).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 65).encode_image(&image).map_err(|e| e.to_string())?;
    Ok(Preview { frame, jpeg: Arc::new(jpeg) })
}

pub fn preview_frame(output: &Path, frame: i64) -> Result<Preview, String> {
    let path = frame_path(output, frame);
    if !valid_png(&path) {
        return Err(format!("프레임 {frame}: 아직 수신되지 않았거나 렌더되지 않았습니다"));
    }
    make_preview(&path, frame)
}

pub fn preview_video(ffmpeg: &Path, video: &Path, frame: i64, start: i64, rate: FrameRate) -> Result<Preview, String> {
    // Seek just before the requested timestamp so fractional frame rates round toward the target.
    let seconds = ((frame - start) as f64 - 0.25).max(0.0) * rate.den as f64 / rate.num as f64;
    let mut command = Command::new(ffmpeg);
    configure_cli(&mut command);
    let result = command
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss"])
        .arg(format!("{seconds:.9}"))
        .arg("-i")
        .arg(video)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(480,iw)':'min(270,ih)':force_original_aspect_ratio=decrease",
            "-c:v",
            "mjpeg",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .output()
        .map_err(|e| format!("MP4 미리보기 실행: {e}"))?;
    if !result.status.success() {
        return Err(format!("MP4 미리보기 실패: {}", String::from_utf8_lossy(&result.stderr)));
    }
    validate_preview(&result.stdout)?;
    Ok(Preview { frame, jpeg: Arc::new(result.stdout) })
}

pub fn render_preview(config: &Config, frame: i64) -> Result<Preview, String> {
    if !(0..MAX_FRAMES).contains(&frame) {
        return Err("미리보기 프레임 범위 오류".into());
    }
    let workspace = TempWorkspace::new()?;
    let path = workspace.root.join("preview.png");
    let mut command = Command::new(&config.cli);
    configure_cli(&mut command);
    command
        .arg("render-frame")
        .arg(&config.project)
        .arg("--comp")
        .arg(&config.comp)
        .arg("--frame")
        .arg(frame.to_string())
        .arg("--max-side")
        .arg("480")
        .arg("--out")
        .arg(&path);
    if config.gpu {
        command.arg("--gpu");
    }
    let result = command.output().map_err(|e| format!("미리보기 CLI 실행: {e}"))?;
    if !result.status.success() {
        if config.render.automatic && config.gpu {
            let mut cpu = config.clone();
            cpu.gpu = false;
            cpu.render.automatic = false;
            return render_preview(&cpu, frame);
        }
        return Err(format!("미리보기 실패: {}", String::from_utf8_lossy(&result.stderr).chars().take(1500).collect::<String>()));
    }
    make_preview(&path, frame)
}

pub fn timeline(state: &State) -> impl Iterator<Item = (i64, i64, u8)> + '_ {
    state.chunks.iter().map(|c| {
        (
            c.start,
            c.end,
            match c.status {
                ChunkStatus::Pending => 0,
                ChunkStatus::Running => 1,
                ChunkStatus::Done => 2,
                ChunkStatus::Failed => 3,
            },
        )
    })
}

fn validate_preview(bytes: &[u8]) -> Result<(), String> {
    let (w, h) =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg).into_dimensions().map_err(|e| format!("미리보기 JPEG: {e}"))?;
    if w == 0 || h == 0 || w > 480 || h > 270 {
        return Err("미리보기 해상도 제한 초과".into());
    }
    Ok(())
}

fn connect_to_host(address: &str) -> Result<TcpStream, String> {
    let target = address
        .trim()
        .parse::<SocketAddr>()
        .map_err(|_| format!("호스트 주소 '{address}'가 올바르지 않습니다. 호스트 PC의 고정 LAN IP와 포트를 입력하세요 (예: 192.168.0.10:9778)"))?;
    TcpStream::connect_timeout(&target, Duration::from_secs(6)).map_err(|error| {
        let reason = match error.kind() {
            std::io::ErrorKind::ConnectionRefused => "호스트가 이 IP:포트에서 대기하지 않습니다. 호스트 앱에서 '호스트 열기'가 완료됐는지 확인하세요.",
            std::io::ErrorKind::TimedOut => "연결 시간이 초과됐습니다. 두 PC의 LAN 연결, 호스트 IP, Windows 방화벽의 TCP 9778 허용을 확인하세요.",
            std::io::ErrorKind::AddrNotAvailable => "이 PC에서 해당 주소로 연결할 수 없습니다. 호스트 PC의 LAN IP를 확인하세요.",
            _ => "호스트 IP와 포트, LAN 연결, 방화벽 설정을 확인하세요.",
        };
        let loopback = if target.ip().is_loopback() {
            " 127.0.0.1은 이 클라이언트 PC 자신입니다. 다른 PC의 호스트에는 호스트의 LAN IP를 입력하세요."
        } else {
            ""
        };
        format!("호스트 연결 실패 ({target}): {error}. {reason}{loopback}")
    })
}

pub fn start_coordinator(config: Config, state: Shared, stop: Arc<AtomicBool>) -> Result<Job, String> {
    config.render.validate()?;
    if !(1..=MAX_FRAMES).contains(&config.chunk_frames) || !(1..=MAX_WORKERS).contains(&config.max_workers) {
        return Err("구간 크기는 1~100,000프레임, 사용할 PC 수는 1~64대여야 합니다".into());
    }
    if !config.final_video.is_absolute() || !config.final_video.parent().is_some_and(Path::is_dir) {
        return Err("최종 MP4의 저장 위치를 선택하세요".into());
    }
    if config.final_video.extension().and_then(|e| e.to_str()).is_none_or(|e| !e.eq_ignore_ascii_case("mp4")) {
        return Err("최종 파일 이름은 .mp4여야 합니다".into());
    }
    if config.final_video.exists() {
        return Err("최종 MP4가 이미 있습니다. 기존 파일을 보호하려면 새 파일 이름을 선택하세요".into());
    }
    let project = config.project.canonicalize().map_err(|error| format!("프로젝트 경로 확인: {error}"))?;
    let mut job = read_job(&config)?;
    job.output = managed_output(&project, &Manifest::from(&job))?;
    if (job.end - job.start).saturating_add(config.chunk_frames - 1) / config.chunk_frames > 100_000 {
        return Err("작업 구간이 너무 많습니다. PC당 작업 구간 크기를 늘리세요".into());
    }
    let listener = TcpListener::bind(&config.address).map_err(|e| format!("서버 열기 {}: {e}", config.address))?;
    listener.set_nonblocking(true).map_err(|e| format!("서버 설정: {e}"))?;
    let output_guard = Arc::new(lock_output(&job.output)?);
    job.output_guard = Arc::downgrade(&output_guard);
    prepare_output(&job)?;
    initialize_coordinator_state(&state, &config, &job, || {
        partition_frames(&job.output, job.start, job.end, config.chunk_frames, |checked| {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            lock(&state).final_status = format!("기존 프레임 확인 중 · {checked} / {}", job.end - job.start);
            true
        })
    })?;
    log(&state, format!("호스트 시작: {} / {}–{}프레임", config.address, job.start, job.end));
    log(
        &state,
        format!(
            "작업 설정: {}×{} / {:.3} FPS / 구간 {}프레임 / PC {}대 / 자동 균형 {} / 품질 {} / 비트레이트 {}kbps",
            job.width,
            job.height,
            job.rate.as_f64(),
            config.chunk_frames,
            config.max_workers,
            config.render.adaptive,
            if config.render.draft { "draft" } else { "best" },
            config.render.video_bitrate
        ),
    );
    let discovery = match listener.local_addr() {
        Ok(address) => match crate::discovery::start_responder(address, stop.clone()) {
            Ok(handle) => Some(handle),
            Err(error) => {
                log(&state, format!("자동 LAN 검색을 사용할 수 없습니다: {error}"));
                None
            }
        },
        Err(error) => {
            log(&state, format!("LAN 검색 주소 확인 실패: {error}"));
            None
        }
    };
    let server_job = job.clone();
    let server_state = state.clone();
    let server_stop = stop.clone();
    let host_config = config.clone();
    thread::spawn(move || {
        while !server_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    let state = server_state.clone();
                    let job = server_job.clone();
                    let config = host_config.clone();
                    let stop = server_stop.clone();
                    let output_guard = output_guard.clone();
                    thread::spawn(move || {
                        let _output_guard = output_guard;
                        if let Err(error) = serve_worker(stream, peer, &config, &job, &state, &stop) {
                            log(&state, format!("{peer}: {error}"));
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
                Err(e) => {
                    log(&server_state, format!("연결 수락 오류: {e}"));
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
        drop(listener);
        if let Some(discovery) = discovery {
            let _ = discovery.join();
        }
        drop(output_guard);
        lock(&server_state).coordinator_active = false;
        log(&server_state, "서버 종료");
    });
    Ok(job)
}

/// Frame validation may read tens of thousands of files. Keep it outside the
/// shared-state lock so the UI and other threads can continue to make progress.
fn initialize_coordinator_state(state: &Shared, config: &Config, job: &Job, scan: impl FnOnce() -> Result<Vec<Chunk>, String>) -> Result<(), String> {
    let chunks = scan()?;
    let mut s = lock(state);
    s.chunks = chunks;
    s.total = job.end - job.start;
    s.output = job.output.clone();
    s.messages.clear();
    s.workers = 0;
    s.worker_info.clear();
    s.max_workers = config.max_workers;
    s.dispatch_enabled = false;
    s.assembly_started = false;
    s.stream_window = None;
    s.final_status = "프레임 렌더링 대기".into();
    s.disabled_workers = config.disabled_workers.clone();
    s.bundle = Arc::new(OnceLock::new());
    s.local_worker = None;
    s.started = None;
    s.finished_elapsed = None;
    s.final_result = None;
    s.coordinator_active = true;
    s.local_preview = None;
    s.latest_preview = None;
    s.local_progress = None;
    s.local_started = None;
    Ok(())
}

fn receive(reader: &mut BufReader<TcpStream>) -> Result<Message, String> {
    let mut bytes = Vec::new();
    let n = reader.take((MAX_LINE + 1) as u64).read_until(b'\n', &mut bytes).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("연결이 닫혔습니다".into());
    }
    if n > MAX_LINE || bytes.last() != Some(&b'\n') {
        return Err("메시지가 너무 길거나 줄 끝이 없습니다".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| format!("잘못된 메시지: {e}"))
}

fn send(stream: &mut TcpStream, message: &Message) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    if bytes.len() > MAX_LINE {
        return Err("전송 메시지가 너무 깁니다".into());
    }
    stream.write_all(&bytes).map_err(|e| e.to_string())
}

fn send_path(stream: &mut TcpStream, path: &Path, expected_len: u64) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("전송 파일 열기 {}: {e}", path.display()))?;
    let mut source = BufReader::with_capacity(1024 * 1024, file.take(expected_len.saturating_add(1)));
    let copied = std::io::copy(&mut source, stream).map_err(|e| format!("파일 전송: {e}"))?;
    if copied != expected_len {
        return Err(format!("전송 중 파일 크기가 변경됐습니다: {}", path.display()));
    }
    Ok(())
}

fn receive_path(reader: &mut BufReader<TcpStream>, path: &Path, len: u64, sha256: &str, durable: bool) -> Result<(), String> {
    if len > MAX_TRANSFER_FILE || sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("파일 크기 또는 체크섬이 잘못됐습니다".into());
    }
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| format!("수신 파일 만들기 {}: {e}", path.display()))?;
    let result = (|| -> Result<(), String> {
        let mut remaining = len;
        let mut hash = Sha256::new();
        while remaining > 0 {
            let buffer = reader.fill_buf().map_err(|e| format!("파일 수신: {e}"))?;
            let n = remaining.min(buffer.len() as u64) as usize;
            if n == 0 {
                return Err("파일 수신 중 연결이 끊겼습니다".into());
            }
            file.write_all(&buffer[..n]).map_err(|e| format!("수신 파일 저장: {e}"))?;
            hash.update(&buffer[..n]);
            reader.consume(n);
            remaining -= n as u64;
        }
        if format!("{:x}", hash.finalize()) != sha256.to_ascii_lowercase() {
            return Err("수신 파일 SHA-256이 다릅니다".into());
        }
        if durable {
            file.sync_all().map_err(|e| format!("수신 파일 확정: {e}"))?;
        }
        Ok(())
    })();
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn send_bundle(stream: &mut TcpStream, bundle: &TransferBundle, job: &Job, options: &RenderOptions) -> Result<(), String> {
    send(
        stream,
        &Message::Bundle {
            options: options.clone(),
            comp: job.comp.clone(),
            project_len: bundle.project.len() as u64,
            project_sha256: bundle.project_sha256.clone(),
            file_count: bundle.files.len(),
            total: job.total,
            fps_num: job.rate.num,
            fps_den: job.rate.den,
            width: job.width,
            height: job.height,
        },
    )?;
    stream.write_all(&bundle.project).map_err(|e| format!("프로젝트 전송: {e}"))?;
    for file in &bundle.files {
        send(stream, &Message::File { name: file.name.clone(), len: file.len, sha256: file.sha256.clone() })?;
        send_path(stream, &file.source, file.len)?;
    }
    Ok(())
}

struct TempWorkspace {
    root: PathBuf,
    cleaned: bool,
}

impl TempWorkspace {
    fn new() -> Result<Self, String> {
        Self::in_directory(&std::env::temp_dir())
    }

    fn in_directory(parent: &Path) -> Result<Self, String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| format!("임시 폴더 시간: {e}"))?.as_nanos();
        let root = parent.join(format!("effectcraft-farm-worker-{}-{now}", std::process::id()));
        std::fs::create_dir(&root).map_err(|e| format!("임시 폴더 만들기: {e}"))?;
        Ok(Self { root, cleaned: false })
    }

    fn cleanup(&mut self) -> Result<(), String> {
        std::fs::remove_dir_all(&self.root).map_err(|e| format!("클라이언트 임시 데이터 삭제 {}: {e}", self.root.display()))?;
        self.cleaned = true;
        Ok(())
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn safe_bundle_name(name: &str) -> bool {
    let path = Path::new(name);
    let mut parts = path.components();
    matches!(parts.next(), Some(std::path::Component::Normal(first)) if first == "media" || first == "fonts")
        && matches!(parts.next(), Some(std::path::Component::Normal(_)))
        && parts.next().is_none()
        && name.len() <= 100
}

fn receive_bundle(reader: &mut BufReader<TcpStream>, config: &mut Config, message: Message) -> Result<(TempWorkspace, Job), String> {
    let Message::Bundle { options, comp, project_len, project_sha256, file_count, total, fps_num, fps_den, width, height } = message else {
        return Err("전송용 프로젝트 정보가 없습니다".into());
    };
    if project_len > 100_000_000 || file_count > MAX_TRANSFER_FILES || project_sha256.len() != 64 || !project_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("전송용 프로젝트 크기 또는 정보가 잘못됐습니다".into());
    }
    let workspace = TempWorkspace::new()?;
    let project_path = workspace.root.join("project.ecproj");
    receive_path(reader, &project_path, project_len, &project_sha256, false)?;
    let mut total_bytes = project_len;
    for _ in 0..file_count {
        let Message::File { name, len, sha256 } = receive(reader)? else {
            return Err("소스 파일 정보가 잘못됐습니다".into());
        };
        if !safe_bundle_name(&name) {
            return Err("허용되지 않는 소스 파일 이름입니다".into());
        }
        total_bytes = total_bytes.checked_add(len).ok_or("전송 크기가 너무 큽니다")?;
        if total_bytes > MAX_TRANSFER_TOTAL {
            return Err("전송 합계가 크기 제한을 넘습니다".into());
        }
        let target = workspace.root.join(&name);
        let parent = target.parent().ok_or("소스 폴더가 없습니다")?;
        std::fs::create_dir_all(parent).map_err(|e| format!("소스 폴더 만들기: {e}"))?;
        receive_path(reader, &target, len, &sha256, false)?;
    }
    let output = workspace.root.join("frames");
    std::fs::create_dir(&output).map_err(|e| format!("임시 프레임 폴더 만들기: {e}"))?;
    config.project = project_path;
    options.validate()?;
    config.render = options;
    if config.render.automatic {
        // Keep GPU rendering enabled until a real render failure requests CPU fallback.
        config.gpu = true;
    }
    config.output = output;
    config.comp = comp;
    config.range_start = 0;
    config.range_end = total;
    let job = read_job_without_preflight(config)?;
    if job.total != total || job.rate.num != fps_num || job.rate.den != fps_den || job.width != width || job.height != height {
        return Err("호스트 작업 설정이 전송된 프로젝트와 다릅니다".into());
    }
    Ok((workspace, job))
}

fn serve_worker(mut stream: TcpStream, peer: SocketAddr, config: &Config, job: &Job, state: &Shared, stop: &AtomicBool) -> Result<(), String> {
    // On Windows, sockets accepted by a nonblocking listener can remain
    // nonblocking. The protocol uses blocking reads and writes on this stream.
    stream.set_nonblocking(false).map_err(|e| format!("클라이언트 소켓 설정: {e}"))?;
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(3600))).map_err(|e| e.to_string())?;
    let mut reader = BufReader::with_capacity(1024 * 1024, stream.try_clone().map_err(|e| e.to_string())?);
    let (name, given_token, protocol, engine) = match receive(&mut reader)? {
        Message::Hello { token, name, protocol, engine } => (name, token, protocol, engine),
        _ => return Err("인증 메시지가 필요합니다".into()),
    };
    if protocol != PROTOCOL_VERSION {
        send(
            &mut stream,
            &Message::Error {
                detail: "호스트와 클라이언트 앱 버전이 다릅니다. 모든 PC를 최신 버전으로 업데이트하세요".into()
            },
        )?;
        return Err("호환되지 않는 클라이언트 버전".into());
    }
    if given_token != config.token || name.len() > 80 {
        send(&mut stream, &Message::Error { detail: "접속 암호가 올바르지 않습니다".into() })?;
        return Err("접속 정보 검증 실패".into());
    }
    let latest = crate::effectcraft_update::latest_version(config.engine.latest.as_deref(), engine.latest.as_deref())?;
    let host_engine = EngineVersion { installed: config.engine.installed.clone(), latest };
    if !check_engine(config, &engine, state)? {
        send(&mut stream, &Message::EffectCraftUpdate { engine: host_engine })?;
        return Err(format!("EffectCraft 업데이트 필요 · 호스트 {} / 클라이언트 {} · 업데이트 후 다시 연결하세요", config.engine.installed, engine.installed));
    }
    let ip = peer.ip().to_string();
    let label = format!("{name} @ {ip}");
    let registration = {
        let mut s = lock(state);
        if s.workers >= MAX_WORKERS || s.next_worker_id == u64::MAX {
            Err("호스트 연결 한도를 넘었습니다")
        } else if s.worker_info.values().any(|worker| worker.connected && worker.ip == ip) {
            Err("이 클라이언트는 이미 연결되어 있습니다")
        } else {
            // A reconnect represents the same PC, not another fleet entry.
            s.worker_info.retain(|_, worker| worker.connected || worker.ip != ip);
            if s.worker_info.len() >= 128 {
                s.worker_info.retain(|_, info| info.connected);
            }
            s.next_worker_id += 1;
            let id = s.next_worker_id;
            s.workers += 1;
            let enabled = !s.disabled_workers.contains(&ip) && !s.disabled_workers.contains(&label);
            let local_frames = if peer.ip().is_loopback() && s.local_worker.as_ref().is_some_and(|local| local.peer == peer) {
                s.local_worker.take().map(|local| local.frames)
            } else {
                None
            };
            s.worker_info.insert(
                id,
                WorkerInfo {
                    id,
                    ip: ip.clone(),
                    label: label.clone(),
                    enabled,
                    connected: true,
                    assigned: None,
                    current_done: 0,
                    completed_frames: 0,
                    started: None,
                    fps: 0.0,
                    transferred_bytes: 0,
                    transfer_seconds: 0.0,
                    preview: None,
                    ready: local_frames.is_some(),
                    profile: String::new(),
                },
            );
            Ok((id, local_frames))
        }
    };
    let (worker_id, local_frames) = match registration {
        Ok(worker) => worker,
        Err(detail) => {
            send(&mut stream, &Message::Error { detail: detail.into() })?;
            return Err(detail.into());
        }
    };
    let queue = lock(state).queue_session;
    if let Err(error) = send(&mut stream, &Message::Ready { comp: job.comp.clone(), queue, engine: host_engine }) {
        let mut s = lock(state);
        s.workers = s.workers.saturating_sub(1);
        s.worker_info.remove(&worker_id);
        return Err(error);
    }
    log(state, format!("{label} 연결"));
    let mut assigned: Option<(i64, i64)> = None;
    let mut prepared = local_frames.is_some();
    let mut received_frames = 0_i64;
    let mut last_transfer_log = Instant::now();
    let result = (|| -> Result<(), String> {
        loop {
            match receive(&mut reader) {
                Ok(Message::Request) if assigned.is_none() => {
                    if stop.load(Ordering::Relaxed) {
                        send(&mut stream, &Message::Finished)?;
                        break Ok(());
                    }
                    let may_prepare = {
                        let s = lock(state);
                        s.dispatch_enabled
                            && s.worker_info.get(&worker_id).is_some_and(|worker| worker.enabled)
                            && s.chunks.iter().any(|chunk| {
                                chunk.status == ChunkStatus::Pending
                                    || ((config.render.adaptive || config.render.automatic) && chunk.status == ChunkStatus::Running)
                            })
                            && s.chunks.iter().filter(|chunk| chunk.status == ChunkStatus::Running).count() < s.max_workers
                    };
                    if may_prepare && !prepared {
                        log(state, format!("{label}: 프로젝트와 소스 전송 중"));
                        let cache = { lock(state).bundle.clone() };
                        let bundle = cache.get_or_init(|| build_bundle(config, job).map(Arc::new)).clone();
                        let transfer_started = Instant::now();
                        let transfer = bundle.and_then(|bundle| {
                            let bytes = bundle.project.len() as u64 + bundle.files.iter().map(|f| f.len).sum::<u64>();
                            log(state, format!("{label}: 소스 {}개 · {:.1} MiB 전송", bundle.files.len(), bytes as f64 / 1048576.0));
                            send_bundle(&mut stream, &bundle, job, &config.render)
                        });
                        if let Err(error) = transfer {
                            let _ = send(&mut stream, &Message::Error { detail: error.clone() });
                            return Err(error);
                        }
                        prepared = true;
                        if let Some(info) = lock(state).worker_info.get_mut(&worker_id) {
                            info.ready = true;
                        }
                        log(state, format!("{label}: 소스 전송 완료 · {:.2}초", transfer_started.elapsed().as_secs_f64()));
                        continue;
                    }
                    let next = {
                        let mut s = lock(state);
                        let finished = s.chunks.iter().all(|c| matches!(c.status, ChunkStatus::Done | ChunkStatus::Failed));
                        let enabled = prepared && s.dispatch_enabled && s.worker_info.get(&worker_id).is_some_and(|w| w.enabled);
                        let available = s.chunks.iter().filter(|c| c.status == ChunkStatus::Running).count() < s.max_workers;
                        if finished {
                            None
                        } else if enabled && available {
                            claim_chunk(&mut s, worker_id, &label, &config.render)
                        } else {
                            None
                        }
                    };
                    match next {
                        Some((start, end)) => {
                            assigned = next;
                            received_frames = 0;
                            send(&mut stream, &Message::Assign { start, end, fps_num: job.rate.num, fps_den: job.rate.den, comp: job.comp.clone() })?;
                        }
                        None => {
                            let s = lock(state);
                            let chunks_finished = s.dispatch_enabled && s.chunks.iter().all(|c| matches!(c.status, ChunkStatus::Done | ChunkStatus::Failed));
                            // Queue clients reconnect after Finished for the next job. Keep
                            // them attached while this job is still being assembled.
                            let finished = chunks_finished && !(s.queue_session && s.assembly_started && s.final_result.is_none());
                            drop(s);
                            send(&mut stream, if finished { &Message::Finished } else { &Message::Wait })?;
                            if finished {
                                break Ok(());
                            }
                        }
                    }
                }
                Ok(Message::Profile { detail }) if prepared && detail.len() <= 1024 => {
                    let mut s = lock(state);
                    if let Some(info) = s.worker_info.get_mut(&worker_id) {
                        info.profile = detail.replace(['\r', '\n'], " ");
                        // Calibration happens before the first frame, not in the measured render time.
                        if info.current_done == 0 && assigned.is_some() {
                            info.started = Some(Instant::now());
                        }
                    }
                    s.event("INFO", "resources", format!("{label}: {detail}"));
                }
                Ok(Message::Progress { start, end, done }) if assigned == Some((start, end)) => {
                    if done < 0 || done > end - start {
                        break Err("클라이언트 진행률이 작업 범위를 벗어났습니다".into());
                    }
                    let mut s = lock(state);
                    if let Some(info) = s.worker_info.get_mut(&worker_id) {
                        if done < info.current_done {
                            break Err("클라이언트 진행률이 역행했습니다".into());
                        }
                        info.current_done = done;
                    }
                    let idle = s.worker_info.values().any(|w| w.id != worker_id && w.connected && w.enabled && w.ready && w.assigned.is_none());
                    let running = s.chunks.iter().filter(|c| c.status == ChunkStatus::Running).count();
                    let can_share = (config.render.adaptive || config.render.automatic)
                        && idle
                        && running < s.max_workers
                        && !s
                            .chunks
                            .iter()
                            .any(|c| c.status == ChunkStatus::Pending && s.stream_window.is_none_or(|(next, capacity)| c.start < next + capacity))
                        && end - start - done >= 2;
                    let mut new_end = end;
                    if can_share {
                        new_end = start + done + (end - start - done + 1) / 2;
                        if let Some(chunk) = s.chunks.iter_mut().find(|c| c.start == start && c.end == end && c.status == ChunkStatus::Running) {
                            chunk.end = new_end;
                            let attempts = chunk.attempts;
                            s.chunks.push(Chunk { start: new_end, end, status: ChunkStatus::Pending, attempts, worker: String::new() });
                            assigned = Some((start, new_end));
                            if let Some(info) = s.worker_info.get_mut(&worker_id) {
                                info.assigned = assigned;
                            }
                            s.event("INFO", "scheduler", format!("{label}: 남은 {new_end}–{end}프레임을 대기 PC에 재분배"));
                        }
                    }
                    drop(s);
                    send(&mut stream, &Message::Continue { end: new_end })?;
                }
                Ok(Message::Preview { frame, len }) if assigned.is_some() => {
                    let (start, end) = assigned.ok_or("미리보기 작업이 없습니다")?;
                    if frame < start || frame >= end || len == 0 || len > 256 * 1024 {
                        break Err("미리보기 범위 또는 크기가 잘못됐습니다".into());
                    }
                    let mut jpeg = vec![0; len];
                    reader.read_exact(&mut jpeg).map_err(|e| format!("미리보기 수신: {e}"))?;
                    validate_preview(&jpeg)?;
                    let preview = Preview { frame, jpeg: Arc::new(jpeg) };
                    let mut s = lock(state);
                    s.latest_preview = Some(preview.clone());
                    if let Some(info) = s.worker_info.get_mut(&worker_id) {
                        info.preview = Some(preview);
                    }
                }
                Ok(message @ (Message::Frame { .. } | Message::LocalFrame { .. })) if assigned.is_some() => {
                    let transfer_started = Instant::now();
                    let (start, end) = assigned.ok_or("작업 구간이 없습니다")?;
                    let (frame, remote) = match message {
                        Message::Frame { frame, len, sha256 } => (frame, Some((len, sha256))),
                        Message::LocalFrame { frame } => (frame, None),
                        _ => break Err("프레임 메시지가 잘못됐습니다".into()),
                    };
                    if frame != start.saturating_add(received_frames) || frame >= end || remote.as_ref().is_some_and(|(len, _)| *len > 512 * 1024 * 1024) {
                        break Err("프레임 번호 또는 크기가 작업 지시와 다릅니다".into());
                    }
                    let target = frame_path(&job.output, frame);
                    let (partial, len) = if let Some((len, sha256)) = remote {
                        let partial = job.output.join(format!("frame_{frame:05}.worker_{worker_id}.partial"));
                        receive_path(&mut reader, &partial, len, &sha256, config.render.durable_writes)?;
                        (partial, len)
                    } else if let Some(directory) = &local_frames {
                        let path = frame_path(directory, frame);
                        if config.render.durable_writes {
                            std::fs::OpenOptions::new()
                                .write(true)
                                .open(&path)
                                .and_then(|file| file.sync_all())
                                .map_err(|e| format!("로컬 프레임 동기화: {e}"))?;
                        }
                        (path, 0)
                    } else {
                        break Err("이 연결에서는 로컬 프레임을 사용할 수 없습니다".into());
                    };
                    if !valid_png(&partial) {
                        let _ = std::fs::remove_file(&partial);
                        break Err(format!("수신 프레임 {frame}이 손상됐습니다"));
                    }
                    if let Err(error) = std::fs::rename(&partial, &target) {
                        let _ = std::fs::remove_file(&partial);
                        break Err(format!("프레임 확정: {error}"));
                    }
                    received_frames += 1;
                    let mut s = lock(state);
                    if let Some(info) = s.worker_info.get_mut(&worker_id) {
                        info.current_done = info.current_done.max(received_frames);
                        info.transferred_bytes += len;
                        info.transfer_seconds += transfer_started.elapsed().as_secs_f64();
                    }
                    if len > 0 && last_transfer_log.elapsed() >= Duration::from_secs(5) {
                        s.event(
                            "DEBUG",
                            "frame",
                            format!("{label}: 프레임 {frame} 검증·저장 · {len} bytes · {:.3}초", transfer_started.elapsed().as_secs_f64()),
                        );
                        last_transfer_log = Instant::now();
                    }
                }
                Ok(Message::Complete { start, end, detail, .. }) if assigned == Some((start, end)) => {
                    let verified = received_frames == end - start;
                    {
                        let mut s = lock(state);
                        if let Some(chunk) = s.chunks.iter_mut().find(|c| c.start == start && c.end == end) {
                            chunk.attempts = chunk.attempts.saturating_add(1);
                            chunk.status = if verified {
                                ChunkStatus::Done
                            } else if chunk.attempts >= config.render.retries {
                                ChunkStatus::Failed
                            } else {
                                ChunkStatus::Pending
                            };
                            if chunk.status == ChunkStatus::Failed {
                                s.final_status = format!("{start}–{end} 구간이 {}번 실패했습니다", config.render.retries);
                            }
                            s.note(format!("{label}: {start}–{end} {} {detail}", if verified { "완료" } else { "실패" }));
                        }
                        if let Some(info) = s.worker_info.get_mut(&worker_id) {
                            if verified {
                                info.completed_frames = info.completed_frames.saturating_add(end - start);
                                let elapsed = info.started.map_or(0.0, |at| at.elapsed().as_secs_f64());
                                if elapsed > 0.0 {
                                    let measured = (end - start) as f64 / elapsed;
                                    info.fps = if info.fps > 0.0 { info.fps * 0.3 + measured * 0.7 } else { measured };
                                }
                            }
                            info.assigned = None;
                            info.current_done = 0;
                        }
                        if !verified {
                            retain_received_prefix(&mut s, start, end, received_frames);
                        }
                    }
                    assigned = None;
                    if verified {
                        maybe_start_assembly(config, job, state);
                    }
                }
                Ok(Message::Disconnect) => break Ok(()),
                Ok(Message::Error { detail }) => break Err(detail),
                Ok(_) => break Err("예상하지 않은 작업 메시지입니다".into()),
                Err(e) => break Err(e),
            }
        }
    })();
    if let Some((start, end)) = assigned {
        let mut s = lock(state);
        if let Some(chunk) = s.chunks.iter_mut().find(|c| c.start == start && c.end == end && c.status == ChunkStatus::Running) {
            chunk.attempts = chunk.attempts.saturating_add(1);
            chunk.status = if chunk.attempts >= config.render.retries { ChunkStatus::Failed } else { ChunkStatus::Pending };
        }
        retain_received_prefix(&mut s, start, end, received_frames);
        s.event("WARN", "scheduler", format!("{label}: 연결 종료 · {start}–{end} 공용 대기열로 반환"));
        drop(s);
        maybe_start_assembly(config, job, state);
    }
    let mut s = lock(state);
    s.workers = s.workers.saturating_sub(1);
    if let Some(info) = s.worker_info.get_mut(&worker_id) {
        info.connected = false;
        info.assigned = None;
        info.current_done = 0;
    }
    result
}

pub fn set_worker_enabled(state: &Shared, id: u64, enabled: bool) -> Option<(String, String)> {
    let mut s = lock(state);
    let worker = s.worker_info.get_mut(&id)?;
    worker.enabled = enabled;
    let ip = worker.ip.clone();
    let label = worker.label.clone();
    s.disabled_workers.retain(|saved| saved != &ip && saved != &label);
    if !enabled {
        s.disabled_workers.push(ip.clone());
    }
    Some((ip, label))
}

pub fn begin_render(config: &Config, job: &Job, state: &Shared, stop: &Arc<AtomicBool>) {
    let ffmpeg = (config.render.automatic || config.render.nvenc).then(|| crate::encoding::locate(&config.render.ffmpeg, &config.cli).ok()).flatten();
    {
        let mut s = lock(state);
        if s.dispatch_enabled {
            return;
        }
        if ffmpeg.is_some() && job.end - job.start > 24 && s.chunks.iter().any(|chunk| chunk.status == ChunkStatus::Pending) {
            let rgba_bytes = (u64::from(job.width) * u64::from(job.height)).saturating_mul(4).max(1);
            let participants = s.worker_info.values().filter(|info| info.connected && info.enabled).count().min(s.max_workers) as u64;
            let capacity = ((512 * 1024 * 1024) / rgba_bytes).clamp(32.max(participants * 2), 256) as i64;
            s.stream_window = Some((job.start, capacity));
        }
        s.dispatch_enabled = true;
        s.started = Some(Instant::now());
        s.final_status = "프레임 렌더링 중".into();
        s.note("호스트가 렌더링을 시작했습니다");
    }
    if let Some(ffmpeg) = ffmpeg.filter(|_| lock(state).stream_window.is_some()) {
        let (config, job, state, stop) = (config.clone(), job.clone(), state.clone(), stop.clone());
        let output_guard = job.output_guard.upgrade();
        thread::spawn(move || {
            let _output_guard = output_guard;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| assemble_ffmpeg(&config, &job, &state, &ffmpeg, Some(&stop))))
                .unwrap_or_else(|_| Err("렌더링과 동시 MP4 인코딩 중 오류가 발생했습니다".into()));
            if result.is_err() {
                let mut s = lock(&state);
                let untouched = s.stream_window.is_some_and(|(next, _)| next == job.start);
                if stop.load(Ordering::Relaxed) && !s.assembly_started {
                    s.dispatch_enabled = false;
                    s.stream_window = None;
                    return;
                }
                if untouched {
                    s.stream_window = None;
                    s.assembly_started = false;
                    s.event("WARN", "encoder", "동시 인코딩을 시작하지 못했습니다. 프레임 수신 후 인코딩합니다");
                    drop(s);
                    maybe_start_assembly(&config, &job, &state);
                    return;
                }
                s.dispatch_enabled = false;
            }
            finish_assembly(&config, &job, &state, result);
        });
        return;
    }
    maybe_start_assembly(config, job, state);
}

pub fn run_worker(mut config: Config, state: Shared, stop: Arc<AtomicBool>, mut job: Option<Job>) -> Result<(), String> {
    lock(&state).engine_mismatch = false;
    if !config.cli.is_file() {
        return Err(format!("렌더 CLI 파일이 없습니다: {}", config.cli.display()));
    }
    let mut stream = connect_to_host(&config.address)?;
    stream.set_nodelay(true).map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(Duration::from_secs(3600))).map_err(|e| e.to_string())?;
    let mut reader = BufReader::with_capacity(1024 * 1024, stream.try_clone().map_err(|e| e.to_string())?);
    let name = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "worker".into());
    let local = job.is_some();
    let mut workspace = None;
    let local_peer = if let Some(job) = &mut job {
        let peer = stream.local_addr().map_err(|e| format!("로컬 워커 소켓 확인: {e}"))?;
        if !peer.ip().is_loopback() || !stream.peer_addr().is_ok_and(|host| host.ip().is_loopback()) {
            return Err("로컬 워커는 같은 PC의 호스트에 연결해야 합니다".into());
        }
        // Stage on the same volume so the coordinator can publish each frame by renaming it.
        let staging = TempWorkspace::in_directory(&job.output)?;
        config.output = staging.root.clone();
        job.output = staging.root.clone();
        workspace = Some(staging);
        lock(&state).local_worker = Some(LocalWorker { peer, frames: job.output.clone() });
        Some(peer)
    } else {
        None
    };
    let hello = Message::Hello { token: config.token.clone(), name, protocol: PROTOCOL_VERSION, engine: config.engine.clone() };
    let ready = send(&mut stream, &hello).and_then(|()| receive(&mut reader));
    if let Some(peer) = local_peer {
        let mut s = lock(&state);
        if s.local_worker.as_ref().is_some_and(|registration| registration.peer == peer) {
            s.local_worker = None;
        }
    }
    let comp = match ready? {
        Message::Ready { comp, queue, engine } => {
            if !check_engine(&config, &engine, &state)? {
                lock(&state).engine_mismatch = true;
                return Err("호스트와 EffectCraft 버전을 맞춘 뒤 다시 연결하세요".into());
            }
            let mut state = lock(&state);
            state.remote_queue = queue;
            state.worker_comp = Some(comp.clone());
            comp
        }
        Message::EffectCraftUpdate { engine } => {
            lock(&state).engine_mismatch = true;
            check_engine(&config, &engine, &state)?;
            return Err(format!("EffectCraft 업데이트 필요 · 이 PC {} / 호스트 {} · 업데이트 후 다시 연결하세요", config.engine.installed, engine.installed));
        }
        Message::Error { detail } => return Err(detail),
        _ => return Err("서버 인증 응답이 잘못됐습니다".into()),
    };
    if local {
        log(&state, "로컬 워커가 원본 프로젝트와 미디어를 직접 사용합니다");
    }
    let mut check_local_project = local;
    let mut previous_profile = String::new();
    let mut last_preview = None::<Instant>;
    let mut frame_bytes = Vec::new();
    log(&state, format!("호스트 연결 완료 · {comp} · 렌더 지시 대기"));
    // The local directory must outlive every frame notification, including on stop.
    while local || !stop.load(Ordering::Relaxed) {
        send(&mut stream, &Message::Request)?;
        match receive(&mut reader)? {
            message @ Message::Bundle { .. } if workspace.is_none() => {
                log(&state, "호스트에서 프로젝트·소스 수신 중");
                let (received_workspace, received_job) = receive_bundle(&mut reader, &mut config, message)?;
                if received_job.comp != comp {
                    return Err("호스트 컴포지션 지시가 변경됐습니다".into());
                }
                log(&state, format!("렌더 준비 완료: {}", received_job.comp));
                job = Some(received_job);
                workspace = Some(received_workspace);
            }
            Message::Assign { start, end, fps_num, fps_den, comp } => {
                let job = job.as_ref().ok_or("호스트 프로젝트를 아직 받지 못했습니다")?;
                if start < job.start || end <= start || end > job.end || fps_num != job.rate.num || fps_den != job.rate.den || comp != job.comp {
                    return Err("서버 작업 범위 또는 설정이 프로젝트와 다릅니다".into());
                }
                if check_local_project {
                    checked_project_bytes(&config, job)?;
                    check_local_project = false;
                }
                let resources = crate::resources::Resources::detect();
                if config.render.automatic {
                    // Lower preview work under memory pressure; image quality is unchanged.
                    config.render.preview_seconds =
                        config.render.preview_seconds.max(if resources.available_memory > 0 && resources.available_memory < 2 << 30 { 10 } else { 3 });
                }
                let profile = resources.summary(resources.threads(job.width, job.height), config.gpu);
                lock(&state).local_profile = profile.clone();
                if profile != previous_profile {
                    send(&mut stream, &Message::Profile { detail: profile.clone() })?;
                    lock(&state).event("INFO", "resources", &profile);
                    previous_profile = profile;
                }
                log(&state, format!("렌더링: {start}–{end}"));
                lock(&state).event(
                    "DEBUG",
                    "cli",
                    format!(
                        "실행 {} · 프로젝트 {} · 컴포지션 {} · GPU {} · 품질 {}",
                        config.cli.display(),
                        config.project.display(),
                        job.comp,
                        config.gpu,
                        if config.render.draft { "draft" } else { "best" }
                    ),
                );
                let render_started = Instant::now();
                {
                    let mut state = lock(&state);
                    state.local_started = Some(render_started);
                    state.local_progress = Some((start, end, 0));
                }
                let original_end = end;
                let mut assigned_end = end;
                let mut sent_until = start;
                let mut last_report = Instant::now();
                let mut last_share_check = None::<Instant>;
                let mut preview_error_reported = false;
                let mut preview_interval = config.render.preview_seconds;
                let result = render_chunk(&config, job, start, end, |done| {
                    let done = done.min(assigned_end - start);
                    lock(&state).local_progress = Some((start, assigned_end, done));
                    if done > 0 && config.render.previews && last_preview.is_none_or(|last| last.elapsed().as_secs() >= preview_interval as u64) {
                        let frame = start + done - 1;
                        let preview_started = Instant::now();
                        match make_preview(&frame_path(&job.output, frame), frame) {
                            Ok(preview) => {
                                send(&mut stream, &Message::Preview { frame, len: preview.jpeg.len() })?;
                                stream.write_all(&preview.jpeg).map_err(|e| e.to_string())?;
                                lock(&state).local_preview = Some(preview);
                            }
                            Err(error) if !preview_error_reported => {
                                lock(&state).event("WARN", "preview", error);
                                preview_error_reported = true;
                            }
                            Err(_) => {}
                        }
                        // Bound future preview overhead to roughly 2% of elapsed time.
                        if config.render.automatic {
                            let seconds = (preview_started.elapsed().as_secs_f64() * 50.0).ceil() as u32;
                            // Applied after this chunk to keep the running render's config immutable.
                            preview_interval = preview_interval.max(seconds.clamp(3, 30));
                        }
                        last_preview = Some(Instant::now());
                    }
                    // The CLI keeps rendering while this thread uploads completed PNGs.
                    while sent_until < start + done {
                        let path = frame_path(&job.output, sent_until);
                        if local {
                            send(&mut stream, &Message::LocalFrame { frame: sent_until })?;
                            sent_until += 1;
                            continue;
                        }
                        let len = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
                        if len > 512 * 1024 * 1024 {
                            return Err("전송 프레임이 512MB를 넘습니다".into());
                        }
                        if len <= 8 * 1024 * 1024 {
                            frame_bytes.resize(len as usize, 0);
                            std::fs::File::open(&path).and_then(|mut file| file.read_exact(&mut frame_bytes)).map_err(|e| format!("전송 프레임 읽기: {e}"))?;
                            send(&mut stream, &Message::Frame { frame: sent_until, len, sha256: project_hash(&frame_bytes) })?;
                            stream.write_all(&frame_bytes).map_err(|e| format!("프레임 전송: {e}"))?;
                        } else {
                            let sha256 = file_sha256(&path)?;
                            send(&mut stream, &Message::Frame { frame: sent_until, len, sha256 })?;
                            send_path(&mut stream, &path, len)?;
                        }
                        std::fs::remove_file(&path).map_err(|e| format!("전송한 임시 프레임 삭제: {e}"))?;
                        sent_until += 1;
                    }
                    if (config.render.adaptive || config.render.automatic)
                        && assigned_end - start - done >= 2
                        && last_share_check.is_none_or(|last| last.elapsed() >= WORK_SHARE_INTERVAL)
                    {
                        send(&mut stream, &Message::Progress { start, end: assigned_end, done })?;
                        match receive(&mut reader)? {
                            Message::Continue { end: new_end } if new_end >= start + done && new_end > start && new_end <= assigned_end => {
                                if new_end < assigned_end {
                                    log(&state, format!("작업 공유: {new_end}–{assigned_end}프레임을 다른 PC가 지원"));
                                    assigned_end = new_end;
                                    lock(&state).local_progress = Some((start, assigned_end, done));
                                }
                            }
                            _ => return Err("호스트 진행 응답이 잘못됐습니다".into()),
                        }
                        last_share_check = Some(Instant::now());
                    }
                    if last_report.elapsed() >= Duration::from_secs(5) || done == end - start {
                        lock(&state).event(
                            "DEBUG",
                            "render",
                            format!(
                                "구간 {start}–{end}: {done}/{} · {:.2} FPS · {:.1}초",
                                end - start,
                                done as f64 / render_started.elapsed().as_secs_f64().max(0.001),
                                render_started.elapsed().as_secs_f64()
                            ),
                        );
                        last_report = Instant::now();
                    }
                    Ok(assigned_end)
                });
                let _ = std::fs::remove_file(job.output.join(format!("cli_{start}_{original_end}.stderr")));
                let end = assigned_end;
                config.render.preview_seconds = preview_interval;
                if result.is_err() && config.render.automatic && config.gpu {
                    config.gpu = false;
                    lock(&state).event("WARN", "autotune", "GPU 렌더 실패: 전송 완료 프레임을 보존하고 다음 배정부터 CPU 경로로 재시도합니다");
                }
                let (ok, detail) = match result {
                    Ok(_) => (
                        true,
                        format!(
                            "{:.2}초 · {:.2} FPS",
                            render_started.elapsed().as_secs_f64(),
                            (end - start) as f64 / render_started.elapsed().as_secs_f64().max(0.001)
                        ),
                    ),
                    Err(e) => (false, e.chars().take(1800).collect::<String>()),
                };
                for frame in sent_until..original_end {
                    let path = frame_path(&job.output, frame);
                    if let Err(error) = std::fs::remove_file(&path)
                        && error.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(format!("임시 프레임 삭제 {}: {error}", path.display()));
                    }
                }
                send(&mut stream, &Message::Complete { start, end, ok, detail: detail.clone() })?;
                if ok {
                    log(&state, format!("구간 {start}–{end} 완료 · 다음 작업 대기"));
                } else {
                    log(&state, format!("구간 {start}–{end} 실패: {detail}"));
                }
            }
            Message::Wait => thread::sleep(Duration::from_millis(200)),
            Message::Finished => {
                log(&state, "모든 작업 완료");
                break;
            }
            Message::Error { detail } => return Err(detail),
            _ => return Err("서버 응답이 잘못됐습니다".into()),
        }
    }
    if stop.load(Ordering::Relaxed) {
        let _ = send(&mut stream, &Message::Disconnect);
    }
    if let Some(mut workspace) = workspace {
        workspace.cleanup()?;
    }
    log(&state, "클라이언트 임시 프로젝트·소스·프레임 삭제 완료");
    Ok(())
}

fn render_chunk(config: &Config, job: &Job, start: i64, end: i64, progress: impl FnMut(i64) -> Result<i64, String>) -> Result<i64, String> {
    render_chunk_controlled(config, job, start, end, None, progress)
}

fn render_chunk_controlled(
    config: &Config,
    job: &Job,
    start: i64,
    end: i64,
    control: Option<(Instant, &AtomicBool)>,
    mut progress: impl FnMut(i64) -> Result<i64, String>,
) -> Result<i64, String> {
    // Remove leftovers from a failed attempt before detecting new completions.
    for frame in start..end {
        let path = frame_path(&config.output, frame);
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| format!("이전 임시 프레임 정리: {e}"))?;
        }
    }
    let mut target_end = progress(0)?;
    if target_end <= start || target_end > end {
        return Err("잘못된 렌더 시작 경계".into());
    }
    let launched_end = target_end;
    // A tiny bias below each boundary ensures the CLI's f64-to-Tick conversion
    // cannot advance a boundary by one tick and skip its frame.
    let start_s = format!("{:.9}", (job.rate.tick_of(start).seconds() - 0.000_001).max(0.0));
    let end_s = format!("{:.9}", (job.rate.tick_of(launched_end).seconds() - 0.000_001).max(0.0));
    let mut command = Command::new(&config.cli);
    configure_cli(&mut command);
    command
        .arg("render")
        .arg(&config.project)
        .arg("--comp")
        .arg(&job.comp)
        .arg("--out")
        .arg(config.output.join("frame_[#####].png"))
        .arg("--format")
        .arg("png")
        .arg("--start")
        .arg(start_s)
        .arg("--end")
        .arg(end_s);
    if config.gpu {
        command.arg("--gpu");
    }
    if config.render.automatic {
        let resources = crate::resources::Resources::detect();
        command.env("RAYON_NUM_THREADS", resources.threads(job.width, job.height).to_string());
    }
    command.arg("--quality").arg(if config.render.draft { "draft" } else { "best" }).arg("--audio").arg("off");
    if let Some(root) = config.project.parent() {
        let fonts = root.join("fonts");
        if fonts.is_dir() {
            command.env("EFFECTCRAFT_FONT_DIRS", fonts);
        }
    }
    let stderr_path = config.output.join(format!("cli_{start}_{end}.stderr"));
    let stderr_file = std::fs::File::create(&stderr_path).map_err(|e| format!("CLI 오류 기록 파일 만들기: {e}"))?;
    command.stdout(Stdio::null()).stderr(Stdio::from(stderr_file));
    let mut child = command.spawn().map_err(|e| format!("렌더 CLI 실행: {e}"))?;
    let mut next = start;
    let mut last_progress = 0_i64;
    let mut yielded = false;
    let status = loop {
        if control.is_some_and(|(deadline, stop)| Instant::now() >= deadline || stop.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("성능 비교 제한 시간/중지 요청".into());
        }
        let current = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("렌더 CLI 상태 확인: {error}"));
            }
        };
        while next < target_end && valid_png(&frame_path(&config.output, next)) {
            next += 1;
        }
        let done = next - start;
        if done != last_progress {
            match progress(done) {
                Ok(new_end) if new_end > start && new_end >= next && new_end <= target_end => target_end = new_end,
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(result.err().unwrap_or_else(|| "잘못된 렌더 종료 경계".into()));
                }
            }
            last_progress = done;
        }
        if target_end < launched_end && next >= target_end {
            let _ = child.kill();
            let status = child.wait().map_err(|e| format!("작업 공유 후 CLI 종료: {e}"))?;
            yielded = true;
            break status;
        }
        if let Some(status) = current {
            break status;
        }
        thread::sleep(Duration::from_millis(config.render.poll_ms));
    };
    if !status.success() && !yielded {
        let tail = crate::encoding::stderr_tail(&stderr_path);
        let _ = std::fs::remove_file(&stderr_path);
        return Err(format!("CLI 종료 {status}: {tail}"));
    }
    let _ = std::fs::remove_file(&stderr_path);
    if next != target_end {
        return Err("CLI는 종료됐지만 일부 PNG 프레임이 없거나 손상됐습니다".into());
    }
    Ok(target_end)
}

fn maybe_start_assembly(config: &Config, job: &Job, state: &Shared) {
    {
        let mut s = lock(state);
        if !s.dispatch_enabled || s.assembly_started || s.chunks.is_empty() || !s.chunks.iter().all(|c| c.status == ChunkStatus::Done) {
            return;
        }
        s.assembly_started = true;
        s.final_status = "호스트에서 최종 MP4 합치는 중".into();
        if s.stream_window.is_some() {
            return;
        }
    }
    let config = config.clone();
    let job = job.clone();
    let state = state.clone();
    let output_guard = job.output_guard.upgrade();
    thread::spawn(move || {
        log(&state, "최종 MP4 출력 시작 · PNG 검증 및 원본 오디오 구성");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| assemble_final(&config, &job, &state)))
            .unwrap_or_else(|_| Err("최종 영상 합치기 중 예상하지 못한 오류가 발생했습니다".into()));
        let _output_guard = output_guard;
        finish_assembly(&config, &job, &state, result);
    });
}

fn finish_assembly(config: &Config, job: &Job, state: &Shared, result: Result<(), String>) {
    let result = result.and_then(|()| clean_frame_files(job, true).map_err(|error| format!("MP4 저장 완료 · 임시 파일 정리 실패: {error}")));
    let mut s = lock(state);
    s.stream_window = None;
    s.finished_elapsed = s.started.map(|at| at.elapsed());
    s.final_status = match &result {
        Ok(()) => format!("최종 영상 완료: {}", config.final_video.display()),
        Err(error) => format!("최종 영상 처리 실패: {error}"),
    };
    s.final_result = Some(result);
    let message = s.final_status.clone();
    s.note(message);
}

fn load_assembly_project(config: &Config, job: &Job) -> Result<(Project, ItemId), String> {
    let bytes = checked_project_bytes(config, job)?;
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("프로젝트 문자 인코딩: {e}"))?;
    let project = Project::from_json(text).map_err(|e| format!("프로젝트 열기: {e}"))?;
    let mut matches = project.comps().filter(|(id, _)| project.item(**id).is_some_and(|item| item.name == job.comp));
    let Some((&comp_id, comp)) = matches.next().filter(|_| matches.next().is_none()) else {
        return Err("원본 컴포지션을 찾을 수 없습니다".into());
    };
    if comp.frame_rate != job.rate || comp.width != job.width || comp.height != job.height || job.end > job.total {
        return Err("프로젝트의 영상 설정이 렌더 작업과 다릅니다".into());
    }
    drop(matches);
    Ok((project, comp_id))
}

fn assembly_project(config: &Config, job: &Job) -> Result<Project, String> {
    let (mut project, comp_id) = load_assembly_project(config, job)?;
    let comp = project.comp(comp_id).ok_or("원본 컴포지션이 사라졌습니다")?.clone();
    if !chunk_complete(&job.output, job.start, job.end) {
        return Err("최종 합치기 전 프레임 파일 검사에 실패했습니다".into());
    }
    for id in selected_items(&project, comp_id)? {
        if let Some(item) = project.item_mut(id)
            && let ItemKind::Footage(footage) = &mut item.kind
        {
            for stored in std::iter::once(&mut footage.path).chain(footage.sequence.iter_mut()).filter(|path| !path.is_empty()) {
                let path = craft_docpath::resolve(stored, Some(&config.project)).map_err(|e| format!("원본 미디어 경로 {stored}: {e}"))?;
                *stored = path.to_string_lossy().into_owned();
            }
        }
    }
    let files: Vec<String> = (job.start..job.end).map(|frame| frame_path(&job.output, frame).to_string_lossy().into_owned()).collect();
    let first = files.first().ok_or("렌더링한 프레임이 없습니다")?.clone();
    let mut footage = Footage {
        path: first,
        kind: FootageKind::Sequence,
        width: job.width,
        height: job.height,
        pixel_aspect: comp.pixel_aspect,
        frame_rate: job.rate,
        has_video: true,
        has_audio: false,
        sequence: files,
        ..Footage::default()
    };
    footage.sync_sequence_duration();
    let item = project.add_item("Farm Render Frames", Default::default(), None, ItemKind::Footage(footage.clone()));
    let mut layer = effectcraft_project::build::layer(
        &mut project,
        &comp,
        "Farm Render Frames",
        LayerSource::Footage { item },
        (job.width, job.height),
        Some(footage.duration),
    );
    layer.start_time = job.rate.tick_of(job.start);
    layer.in_point = layer.start_time;
    layer.out_point = job.rate.tick_of(job.end);
    layer.switches.audio = false;
    let target = project.comp_mut(comp_id).ok_or("원본 컴포지션이 사라졌습니다")?;
    for existing in &mut target.layers {
        existing.switches.video = false;
    }
    target.layers.insert(0, layer);
    Ok(project)
}

fn assemble_final(config: &Config, job: &Job, state: &Shared) -> Result<(), String> {
    if config.final_video.exists() {
        return Err("최종 MP4가 이미 있습니다. 덮어쓰지 않았습니다".into());
    }
    if config.render.nvenc || config.render.automatic {
        match crate::encoding::locate(&config.render.ffmpeg, &config.cli) {
            Ok(ffmpeg) => match assemble_ffmpeg(config, job, state, &ffmpeg, None) {
                Ok(()) => return Ok(()),
                Err(reason) => lock(state).event("WARN", "encoder", format!("{reason} · EffectCraft 출력 경로로 전환")),
            },
            Err(reason) => lock(state).event("WARN", "encoder", format!("{reason} · EffectCraft 출력 경로로 전환")),
        }
    }
    log(state, "최종 인코더: EffectCraft 기본 H.264");
    let mut legacy = config.clone();
    if config.render.automatic {
        // The fallback only assembles existing PNGs; it must also work on a CPU-only host.
        legacy.gpu = false;
    }
    assemble_legacy(&legacy, job)
}

fn assemble_ffmpeg(config: &Config, job: &Job, state: &Shared, ffmpeg: &Path, stop: Option<&AtomicBool>) -> Result<(), String> {
    use crate::encoding::Video;
    let (project, comp_id) = load_assembly_project(config, job)?;
    let comp = project.comp(comp_id).ok_or("컴포지션이 없습니다")?;
    let aspect = comp.pixel_aspect;
    if !aspect.is_finite() || aspect <= 0.0 {
        return Err("잘못된 픽셀 종횡비입니다".into());
    }
    let has_audio = config.render.audio
        && selected_items(&project, comp_id)?
            .into_iter()
            .any(|id| project.item(id).is_some_and(|item| matches!(&item.kind, ItemKind::Footage(f) if f.has_audio || f.kind == FootageKind::Audio)));
    let parent = config.final_video.parent().ok_or("최종 출력 폴더가 없습니다")?;
    let mut workspace = TempWorkspace::in_directory(parent)?;
    let audio = workspace.root.join("mix.wav");
    if has_audio {
        log(state, "원본 오디오 믹싱 시작 · 영상 재렌더링 없이 WAV 출력");
        let errors = workspace.root.join("audio.stderr");
        let mut command = Command::new(&config.cli);
        configure_cli(&mut command);
        command
            .arg("render")
            .arg(&config.project)
            .arg("--comp")
            .arg(&job.comp)
            .arg("--out")
            .arg(&audio)
            .args(["--format", "wav", "--audio", "on"])
            .arg("--start")
            .arg(format!("{:.9}", job.rate.tick_of(job.start).seconds()))
            .arg("--end")
            .arg(format!("{:.9}", job.rate.tick_of(job.end).seconds()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&errors).map_err(|e| e.to_string())?));
        let status = if let Some(stop) = stop {
            let mut child = command.spawn().map_err(|e| format!("오디오 믹싱 CLI 실행: {e}"))?;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) if !stop.load(Ordering::Relaxed) || lock(state).assembly_started => thread::sleep(Duration::from_millis(50)),
                    result => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(result.err().map_or_else(|| "오디오 믹싱이 중지됐습니다".into(), |e| format!("오디오 믹싱 상태 확인: {e}")));
                    }
                }
            }
        } else {
            command.status().map_err(|e| format!("오디오 믹싱 CLI 실행: {e}"))?
        };
        if !status.success() || !std::fs::metadata(&audio).is_ok_and(|m| m.len() > 44) {
            return Err(format!("원본 오디오 믹싱 실패: {}", crate::encoding::stderr_tail(&errors)));
        }
        log(state, "원본 오디오 믹싱 완료");
    }
    let partial = workspace.root.join("partial.mp4");
    let video = Video {
        directory: &job.output,
        start: job.start,
        end: job.end,
        rate: job.rate,
        width: job.width,
        height: job.height,
        pixel_aspect: aspect,
        bitrate: config.render.video_bitrate,
        audio: has_audio.then_some(audio.as_path()),
        output: &partial,
    };
    if let Some(stop) = stop {
        log(state, "FFmpeg 동시 인코딩 · 렌더링 순서대로 PNG를 읽고 삭제합니다");
        for frame in job.start..(job.start + 8).min(job.end) {
            wait_for_frame(job, frame, state, stop, None)?;
        }
    } else if !chunk_complete(&job.output, job.start, job.end) {
        return Err("최종 합치기 전 프레임 파일 검사에 실패했습니다".into());
    }
    let mut encoders = if config.render.automatic || stop.is_some() {
        crate::encoding::rank_encoders(ffmpeg, &video, &workspace.root, |message| lock(state).event("INFO", "autotune", message))
    } else {
        crate::encoding::candidates(job.width, job.height)
    };
    if !config.render.automatic && stop.is_some() {
        let preferred = crate::encoding::candidates(job.width, job.height);
        encoders.sort_by_key(|encoder| preferred.iter().position(|candidate| candidate == encoder));
    }
    if !job.width.is_multiple_of(2) || !job.height.is_multiple_of(2) {
        lock(state).event("WARN", "encoder", "홀수 해상도를 변경하지 않기 위해 CPU YUV444 인코딩을 사용합니다");
    }
    let mut last_error = String::new();
    for encoder in encoders {
        let started = Instant::now();
        log(
            state,
            format!("최종 인코더: {} · FFmpeg {} · {}×{} · {}/{} FPS", encoder.name(), ffmpeg.display(), job.width, job.height, job.rate.num, job.rate.den),
        );
        let errors = workspace.root.join(format!("{}.stderr", encoder.name()));
        let mut last_log = Instant::now();
        let mut feed = |mut input: std::process::ChildStdin, ended: &AtomicBool| -> Result<(), String> {
            let stop = stop.ok_or("렌더링 중지 상태가 없습니다")?;
            for frame in job.start..job.end {
                let path = wait_for_frame(job, frame, state, stop, Some(ended))?;
                let mut file = std::fs::File::open(&path).map_err(|e| format!("인코딩 프레임 열기: {e}"))?;
                std::io::copy(&mut file, &mut input).map_err(|e| format!("FFmpeg 프레임 전송: {e}"))?;
                drop(file);
                std::fs::remove_file(&path).map_err(|e| format!("인코딩 프레임 정리 {}: {e}", path.display()))?;
                if let Some((next, _)) = &mut lock(state).stream_window {
                    *next = frame + 1;
                }
            }
            Ok(())
        };
        let result = crate::encoding::encode(ffmpeg, &video, encoder, &errors, stop.map(|_| &mut feed as &mut _), |done| {
            let mut s = lock(state);
            let status = format!("최종 MP4 {} · {done}/{} 프레임 · {:.1}초", encoder.name(), job.end - job.start, started.elapsed().as_secs_f64());
            if s.assembly_started {
                s.final_status = status.clone();
            }
            if last_log.elapsed() >= Duration::from_secs(5) || done == job.end - job.start {
                s.event("DEBUG", "encoder", status);
                last_log = Instant::now();
            }
        });
        match result {
            Ok(()) => {
                if !std::fs::metadata(&partial).is_ok_and(|m| m.len() > 128) {
                    return Err("FFmpeg MP4 출력이 비어 있습니다".into());
                }
                if let Some(stop) = stop {
                    loop {
                        let s = lock(state);
                        if s.chunks.iter().all(|chunk| chunk.status == ChunkStatus::Done) {
                            break;
                        }
                        if stop.load(Ordering::Relaxed) || s.chunks.iter().any(|chunk| chunk.status == ChunkStatus::Failed) {
                            return Err("완료되지 않은 렌더 작업의 인코딩이 중지됐습니다".into());
                        }
                        drop(s);
                        thread::sleep(Duration::from_millis(25));
                    }
                    checked_project_bytes(config, job)?;
                }
                commit_mp4(&partial, &config.final_video)?;
                if let Err(error) = workspace.cleanup() {
                    lock(state).event("WARN", "encoder", error);
                }
                log(state, format!("{} 최종 MP4 완료 · {:.2}초", encoder.name(), started.elapsed().as_secs_f64()));
                return Ok(());
            }
            Err(error) => {
                if lock(state).stream_window.is_some_and(|(next, _)| next > job.start) {
                    return Err(error);
                }
                lock(state).event("WARN", "encoder", format!("{} 실패 · 다음 작동 경로로 전환: {error}", encoder.name()));
                last_error = error;
            }
        }
    }
    Err(format!("최종 인코딩 경로가 모두 실패했습니다: {last_error}"))
}

fn wait_for_frame(job: &Job, frame: i64, state: &Shared, stop: &AtomicBool, encoder_ended: Option<&AtomicBool>) -> Result<PathBuf, String> {
    let path = frame_path(&job.output, frame);
    loop {
        if encoder_ended.is_some_and(|ended| ended.load(Ordering::Relaxed)) {
            return Err("프레임 공급 중 FFmpeg가 종료됐습니다".into());
        }
        {
            let s = lock(state);
            if (!s.assembly_started && stop.load(Ordering::Relaxed)) || s.chunks.iter().any(|chunk| chunk.status == ChunkStatus::Failed) {
                return Err("프레임 공급이 중지됐습니다".into());
            }
        }
        if valid_png(&path) {
            return Ok(path);
        }
        if lock(state).assembly_started {
            // The last worker can publish the file between validation and completion.
            if valid_png(&path) {
                return Ok(path);
            }
            return Err(format!("인코딩할 프레임 {frame}이 없습니다"));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn assemble_legacy(config: &Config, job: &Job) -> Result<(), String> {
    if config.final_video.exists() {
        return Err(format!("최종 파일이 이미 있습니다. 덮어쓰지 않았습니다: {}", config.final_video.display()));
    }
    let project = assembly_project(config, job)?;
    let workspace = TempWorkspace::new()?;
    let scratch_project = workspace.root.join("assembly.ecproj");
    let json = project.to_file_json().map_err(|e| format!("임시 프로젝트 생성: {e}"))?;
    std::fs::write(&scratch_project, json).map_err(|e| format!("임시 프로젝트 저장: {e}"))?;
    let parent = config.final_video.parent().ok_or("최종 영상 폴더가 없습니다")?;
    let output = TempWorkspace::in_directory(parent)?;
    let partial = output.root.join("partial.mp4");
    let start_s = format!("{:.9}", (job.rate.tick_of(job.start).seconds() - 0.000_001).max(0.0));
    let end_s = format!("{:.9}", (job.rate.tick_of(job.end).seconds() - 0.000_001).max(0.0));
    let mut command = Command::new(&config.cli);
    configure_cli(&mut command);
    command
        .arg("render")
        .arg(&scratch_project)
        .arg("--comp")
        .arg(&job.comp)
        .arg("--out")
        .arg(&partial)
        .arg("--format")
        .arg("h264")
        .arg("--start")
        .arg(start_s)
        .arg("--end")
        .arg(end_s)
        .arg("--audio")
        .arg(if config.render.audio { "auto" } else { "off" })
        .arg("--bitrate")
        .arg(config.render.video_bitrate.to_string());
    if config.gpu {
        command.arg("--gpu");
    }
    let output = command.output().map_err(|e| format!("최종 렌더 CLI 실행: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.chars().rev().take(800).collect::<String>().chars().rev().collect();
        return Err(format!("최종 영상 출력 실패 ({}): {tail}", output.status));
    }
    if std::fs::metadata(&partial).map_err(|e| format!("최종 임시 파일 검사: {e}"))?.len() < 128 {
        return Err(format!("최종 임시 MP4가 비어 있습니다: {}", partial.display()));
    }
    commit_mp4(&partial, &config.final_video)
}

fn commit_mp4(partial: &Path, output: &Path) -> Result<(), String> {
    #[cfg(windows)]
    let result = {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileW(source: *const u16, target: *const u16) -> i32;
        }
        let source_path = partial.canonicalize().map_err(|e| format!("임시 MP4 경로 확인: {e}"))?;
        let target_path = output
            .parent()
            .ok_or("최종 출력 폴더가 없습니다")?
            .canonicalize()
            .map_err(|e| format!("최종 출력 폴더 확인: {e}"))?
            .join(output.file_name().ok_or("최종 파일 이름이 없습니다")?);
        let source = source_path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let target = target_path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        // SAFETY: Both paths are null-terminated UTF-16 buffers valid throughout the call.
        if unsafe { MoveFileW(source.as_ptr(), target.as_ptr()) } == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    };
    #[cfg(not(windows))]
    let result = std::fs::hard_link(partial, output);
    result.map_err(|e| format!("최종 MP4 확정 {}: {e}", output.display()))
}

#[cfg(test)]
fn worker_snapshot(state: &Shared) -> (Vec<WorkerInfo>, String) {
    let s = lock(state);
    (s.worker_info.values().cloned().collect(), s.final_status.clone())
}

pub fn progress_snapshot(state: &Shared) -> (i64, i64, usize, usize) {
    progress_metrics(&lock(state))
}

pub fn progress_metrics(s: &State) -> (i64, i64, usize, usize) {
    let mut done = 0_i64;
    let mut failed = 0_usize;
    let running = s.worker_info.values().filter_map(|worker| worker.assigned.map(|range| (range, worker.current_done))).collect::<BTreeMap<_, _>>();
    for chunk in &s.chunks {
        match chunk.status {
            ChunkStatus::Done => done = done.saturating_add(chunk.end - chunk.start),
            ChunkStatus::Running => {
                if let Some(progress) = running.get(&(chunk.start, chunk.end)) {
                    done = done.saturating_add((*progress).clamp(0, chunk.end - chunk.start));
                }
            }
            ChunkStatus::Failed => failed += 1,
            ChunkStatus::Pending => {}
        }
    }
    (done.min(s.total), s.total, s.workers, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinator_frame_scan_does_not_lock_shared_state() {
        let state = Arc::new(Mutex::new(State::default()));
        let config = Config {
            engine: EngineVersion::default(),
            project: PathBuf::new(),
            cli: PathBuf::new(),
            output: PathBuf::new(),
            comp: "test".into(),
            address: String::new(),
            token: String::new(),
            gpu: false,
            range_start: 0,
            range_end: 100,
            chunk_frames: 100,
            max_workers: 2,
            final_video: PathBuf::new(),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = Job {
            output_guard: Default::default(),
            draft: false,
            hash: String::new(),
            comp: "test".into(),
            rate: FrameRate::FPS_60,
            total: 100,
            start: 0,
            end: 100,
            width: 64,
            height: 64,
            output: PathBuf::new(),
        };
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let background = state.clone();
        let scan = thread::spawn(move || {
            initialize_coordinator_state(&background, &config, &job, || {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(vec![Chunk { start: 0, end: 100, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }])
            })
            .unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let state_available_during_scan = state.try_lock().is_ok();
        release_tx.send(()).unwrap();
        scan.join().unwrap();
        assert!(state_available_during_scan, "the GUI must be able to read shared state while frames are being scanned");
        assert_eq!(progress_snapshot(&state), (0, 100, 0, 0));
        assert!(lock(&state).coordinator_active);
    }

    #[test]
    fn frame_scan_reports_progress_and_can_be_cancelled() {
        let workspace = TempWorkspace::new().unwrap();
        let mut checkpoints = Vec::new();
        let result = partition_frames(&workspace.root, 0, 200, 20, |checked| {
            checkpoints.push(checked);
            checked < 64
        });
        assert!(result.is_err());
        assert_eq!(checkpoints, vec![0, 64]);
    }

    #[test]
    fn engine_handshake_notifies_only_the_required_computers_before_registering_workers() {
        for (host, client, host_latest, client_latest, host_update, client_update) in [
            ("0.22.0", "0.23.0", None, None, true, false),
            ("0.23.0", "0.22.0", None, None, false, true),
            ("0.22.0", "0.23.0", Some("0.23.1"), None, true, true),
            ("0.23.0", "0.22.0", None, Some("0.23.1"), true, true),
            ("0.22.0", "0.22.0", Some("0.23.1"), None, true, true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let config = Config {
                engine: EngineVersion { installed: host.into(), latest: host_latest.map(str::to_owned) },
                project: PathBuf::new(),
                cli: std::env::current_exe().unwrap(),
                output: PathBuf::new(),
                comp: "Test".into(),
                address: listener.local_addr().unwrap().to_string(),
                token: "test-password".into(),
                gpu: false,
                range_start: 0,
                range_end: 1,
                chunk_frames: 1,
                max_workers: 1,
                final_video: PathBuf::new(),
                disabled_workers: Vec::new(),
                render: RenderOptions::default(),
            };
            let job = Job {
                output_guard: Default::default(),
                draft: false,
                hash: String::new(),
                comp: "Test".into(),
                rate: FrameRate::FPS_60,
                total: 1,
                start: 0,
                end: 1,
                width: 64,
                height: 64,
                output: PathBuf::new(),
            };
            let host_state = Arc::new(Mutex::new(State::default()));
            let server_state = host_state.clone();
            let host_config = config.clone();
            let server = thread::spawn(move || {
                let (stream, peer) = listener.accept().unwrap();
                serve_worker(stream, peer, &host_config, &job, &server_state, &AtomicBool::new(false))
            });
            let mut client_config = config;
            client_config.engine = EngineVersion { installed: client.into(), latest: client_latest.map(str::to_owned) };
            let client_state = Arc::new(Mutex::new(State::default()));
            assert!(run_worker(client_config, client_state.clone(), Arc::new(AtomicBool::new(false)), None).is_err());
            assert!(server.join().unwrap().is_err());
            let host_state = host_state.lock().unwrap();
            let client_state = client_state.lock().unwrap();
            assert_eq!(host_state.engine_update.is_some(), host_update);
            assert_eq!(client_state.engine_update.is_some(), client_update);
            assert!(client_state.engine_mismatch);
            assert!(host_state.worker_info.is_empty());
            assert_eq!(host_state.workers, 0);
        }
    }
    use effectcraft_color::Label;
    use effectcraft_project::{Comp, ItemKind};
    use effectcraft_time::Tick;

    fn receive_test_bundle(reader: &mut BufReader<TcpStream>) {
        let Message::Bundle { project_len, file_count, .. } = receive(reader).unwrap() else { panic!("bundle expected") };
        let mut project = vec![0_u8; project_len as usize];
        reader.read_exact(&mut project).unwrap();
        assert!(Project::from_json(std::str::from_utf8(&project).unwrap()).is_ok());
        for _ in 0..file_count {
            let Message::File { len, .. } = receive(reader).unwrap() else { panic!("file expected") };
            std::io::copy(&mut reader.take(len), &mut std::io::sink()).unwrap();
        }
    }

    #[test]
    fn connection_errors_explain_invalid_address_and_closed_local_port() {
        let invalid = connect_to_host("not an address").err().unwrap();
        assert!(invalid.contains("LAN IP"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let closed = connect_to_host(&address.to_string()).err().unwrap();
        assert!(closed.contains("호스트 열기"));
        assert!(closed.contains("127.0.0.1"));
    }

    fn send_test_frames(stream: &mut TcpStream, start: i64, end: i64) {
        for frame in start..end {
            let mut bytes = PNG_HEADER.to_vec();
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            bytes.extend_from_slice(b"IEND");
            bytes.extend_from_slice(&[0, 0, 0, 0]);
            send(stream, &Message::Frame { frame, len: bytes.len() as u64, sha256: project_hash(&bytes) }).unwrap();
            stream.write_all(&bytes).unwrap();
        }
    }

    #[test]
    fn partial_final_frame_counts_without_requiring_aligned_duration() {
        let rate = FrameRate::new(30_000, 1001);
        let boundary = rate.tick_of(70);
        assert_eq!(comp_frame_count(rate, boundary).unwrap(), 70);
        assert_eq!(comp_frame_count(rate, Tick(boundary.0 + 1)).unwrap(), 71);
        assert!(comp_frame_count(rate, Tick::ZERO).is_err());
    }

    #[test]
    fn missing_media_and_sequence_frame_are_reported() {
        let project = std::env::temp_dir().join("farm-preflight-example.ecproj");
        let mut footage = Footage { path: "missing-video.mov".into(), ..Footage::default() };
        footage.sequence.push("missing-frame.png".into());
        let mut missing = BTreeSet::new();
        check_footage(&footage, &project, &mut missing);
        assert_eq!(missing.len(), 2);
        assert!(missing.iter().any(|entry| entry.contains("missing-frame.png")));
    }

    #[test]
    fn unavailable_font_is_reported_before_render() {
        let mut missing = BTreeSet::new();
        check_font("EffectCraft Definitely Missing Test Font 8765", "Regular", &mut missing);
        assert!(missing.iter().any(|entry| entry.contains("EffectCraft Definitely Missing Test Font 8765")));
    }

    #[test]
    fn chunk_partition_has_no_gaps() {
        let chunk_frames = 300_i64;
        let ranges: Vec<_> = (0_i64..15_800).step_by(chunk_frames as usize).map(|a| (a, (a + chunk_frames).min(15_800))).collect();
        assert_eq!(ranges.first(), Some(&(0, 300)));
        assert_eq!(ranges.last(), Some(&(15_600, 15_800)));
        assert!(ranges.windows(2).all(|w| w[0].1 == w[1].0));
    }

    #[test]
    fn scheduler_waits_for_a_batch_at_the_encoder_window_edge() {
        let mut state = State {
            stream_window: Some((0, 32)),
            max_workers: 2,
            chunks: vec![Chunk { start: 31, end: 64, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }],
            ..State::default()
        };
        let options = RenderOptions::default();
        assert_eq!(claim_chunk(&mut state, 1, "worker", &options), None);
        state.stream_window = Some((8, 32));
        assert_eq!(claim_chunk(&mut state, 1, "worker", &options), Some((31, 40)));
    }

    #[test]
    fn invalid_png_is_not_complete() {
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-test-{}", std::process::id()));
        assert!(!chunk_complete(&dir, 0, 1));
    }

    #[test]
    fn errors_are_saved_to_a_diagnostic_log() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-log-{}-{suffix}", std::process::id()));
        let path = dir.join("render-farm.log");
        let mut state = State::with_log_path(Some(path.clone()));
        state.note("CLI 종료 실패: sample error");
        assert!(std::fs::read_to_string(&path).unwrap().contains("CLI 종료 실패: sample error"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn client_workspace_deletes_received_files_and_rejects_traversal_names() {
        assert!(safe_bundle_name("media/asset_000001.png"));
        assert!(!safe_bundle_name("media/../secret.txt"));
        assert!(!safe_bundle_name("C:/secret.txt"));
        let mut workspace = TempWorkspace::new().unwrap();
        let path = workspace.root.join("project.ecproj");
        std::fs::write(&path, b"temporary").unwrap();
        workspace.cleanup().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn chunk_time_bias_keeps_exact_frames() {
        let rate = FrameRate::FPS_60;
        for frame in [0, 300, 15_600, 15_800] {
            let seconds = (rate.tick_of(frame).seconds() - 0.000_001).max(0.0);
            let tick = effectcraft_time::Tick::from_seconds_f64(seconds);
            let first = rate.frame_at(tick);
            let ceil = if rate.tick_of(first) < tick { first + 1 } else { first };
            assert_eq!(ceil, frame);
        }
    }

    #[test]
    fn work_area_uses_ceil_frame_boundaries_and_invalid_area_falls_back() {
        let rate = FrameRate::FPS_60;
        let duration = rate.tick_of(1000);
        assert_eq!(work_frame_range(rate, duration, (rate.tick_of(100), rate.tick_of(900)), 1000), (100, 900));
        assert_eq!(work_frame_range(rate, duration, (rate.tick_of(100) + Tick::from_seconds_f64(0.001), rate.tick_of(900)), 1000), (101, 900));
        assert_eq!(work_frame_range(rate, duration, (rate.tick_of(900), rate.tick_of(100)), 1000), (0, 1000));
    }

    #[test]
    fn project_validation_and_manifest_reject_mixed_jobs() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-{}-{suffix}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let project_path = dir.join("test.ecproj");
        let mut project = Project::default();
        let mut comp = Comp::new(64, 64, FrameRate::FPS_60, Tick::from_seconds_f64(2.0));
        comp.work_area = (FrameRate::FPS_60.tick_of(30), FrameRate::FPS_60.tick_of(90));
        project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(comp)));
        std::fs::write(&project_path, project.to_json()).unwrap();
        let catalog = list_compositions(&project_path).unwrap();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "Test");
        assert_eq!(catalog[0].frames, 120);
        assert_eq!((catalog[0].work_start, catalog[0].work_end), (30, 90));
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path,
            cli: std::env::current_exe().unwrap(),
            output: dir.clone(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "test-pass-123".into(),
            gpu: false,
            range_start: 30,
            range_end: 90,
            chunk_frames: 30,
            max_workers: 2,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        assert_eq!((job.total, job.width, job.height), (120, 64, 64));
        assert_eq!((job.start, job.end), (30, 90));
        prepare_output(&job).unwrap();
        prepare_output(&job).unwrap();
        let mut other = job.clone();
        other.comp = "Other".into();
        assert!(prepare_output(&other).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_frames_isolate_projects_and_jobs() {
        let workspace = TempWorkspace::new().unwrap();
        let project = workspace.root.join("scene.v2.ecproj");
        let second_project = workspace.root.join("second.ecproj");
        let other_parent = workspace.root.join("copy").join("scene.v2.ecproj");
        let mut job = Job {
            output_guard: Default::default(),
            draft: false,
            hash: "project version 1".into(),
            comp: "Main / 테스트".into(),
            rate: FrameRate::FPS_60,
            total: 4,
            start: 1,
            end: 4,
            width: 2,
            height: 2,
            output: PathBuf::new(),
        };
        let manifest = Manifest::from(&job);
        job.output = managed_output(&project, &manifest).unwrap();
        assert_ne!(job.output, managed_output(&second_project, &manifest).unwrap());
        assert_ne!(job.output, managed_output(&other_parent, &manifest).unwrap());
        for other in [
            Job { hash: "project version 2".into(), ..job.clone() },
            Job { comp: "Other".into(), ..job.clone() },
            Job { start: 0, ..job.clone() },
            Job { end: 3, ..job.clone() },
            Job { draft: true, ..job.clone() },
        ] {
            assert_ne!(job.output, managed_output(&project, &Manifest::from(&other)).unwrap());
        }

        let lock = lock_output(&job.output).unwrap();
        assert!(lock_output(&job.output).is_err());
        prepare_output(&job).unwrap();
        drop(lock);
        assert!(lock_output(&job.output).is_ok());
        assert_eq!(job.output, managed_output(&project, &manifest).unwrap());
    }

    #[test]
    fn coordinator_ignores_legacy_frames_and_resumes_managed_frames() {
        let workspace = TempWorkspace::new().unwrap();
        let project_path = workspace.root.join("scene.ecproj");
        let mut project = Project::default();
        project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(2, 2, FrameRate::FPS_60, FrameRate::FPS_60.tick_of(2)))));
        std::fs::write(&project_path, project.to_json()).unwrap();
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path.clone(),
            cli: std::env::current_exe().unwrap(),
            output: PathBuf::new(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "password".into(),
            gpu: false,
            range_start: 0,
            range_end: 2,
            chunk_frames: 2,
            max_workers: 1,
            final_video: workspace.root.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let mut job = read_job(&config).unwrap();
        job.output = managed_output(&project_path.canonicalize().unwrap(), &Manifest::from(&job)).unwrap();
        std::fs::create_dir_all(&job.output).unwrap();
        prepare_output(&job).unwrap();
        image::RgbImage::new(2, 2).save(frame_path(&job.output, 1)).unwrap();
        let legacy = workspace.root.join("scene-frame-share");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("effectcraft-farm.json"), serde_json::to_vec(&Manifest::from(&job)).unwrap()).unwrap();
        image::RgbImage::new(2, 2).save(frame_path(&legacy, 0)).unwrap();

        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let started = start_coordinator(config, state.clone(), stop.clone()).unwrap();
        let progress = progress_snapshot(&state);
        let imported = frame_path(&started.output, 0).exists();
        stop.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while lock(&state).coordinator_active && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!lock(&state).coordinator_active);
        assert_eq!((progress.0, progress.1), (1, 2));
        assert!(!imported);
        assert!(valid_png(&frame_path(&legacy, 0)));
    }

    #[test]
    fn tcp_worker_receives_and_completes_range() {
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-tcp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::default();
        project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(2, 2, FrameRate::FPS_60, FrameRate::FPS_60.tick_of(2)))));
        let project_path = dir.join("test.ecproj");
        std::fs::write(&project_path, project.to_json()).unwrap();
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path,
            cli: std::env::current_exe().unwrap(),
            output: dir.clone(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "password".into(),
            gpu: false,
            range_start: 0,
            range_end: 2,
            chunk_frames: 2,
            max_workers: 1,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        let state = Arc::new(Mutex::new(State {
            chunks: vec![Chunk { start: 0, end: 2, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }],
            total: 2,
            max_workers: 1,
            assembly_started: true,
            output: dir.clone(),
            ..State::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        let server_state = state.clone();
        let server_job = job.clone();
        let server_config = config.clone();
        let server = thread::spawn(move || serve_worker(stream, peer, &server_config, &server_job, &server_state, &AtomicBool::new(false)));
        let mut reader = BufReader::new(client.try_clone().unwrap());
        send(
            &mut client,
            &Message::Hello {
                token: "password".into(),
                name: "test-worker".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Ready { comp, .. }) if comp == "Test"));
        thread::sleep(Duration::from_millis(100));
        send(&mut client, &Message::Request).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Wait)));
        lock(&state).dispatch_enabled = true;
        let worker_id = worker_snapshot(&state).0.first().unwrap().id;
        assert_eq!(set_worker_enabled(&state, worker_id, false).map(|(ip, _)| ip).as_deref(), Some("127.0.0.1"));
        assert_eq!(lock(&state).disabled_workers, vec!["127.0.0.1"]);
        send(&mut client, &Message::Request).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Wait)));
        assert_eq!(set_worker_enabled(&state, worker_id, true).map(|(ip, _)| ip).as_deref(), Some("127.0.0.1"));
        assert!(lock(&state).disabled_workers.is_empty());
        send(&mut client, &Message::Request).unwrap();
        receive_test_bundle(&mut reader);
        send(&mut client, &Message::Request).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Assign { start: 0, end: 2, .. })));
        send(&mut client, &Message::Progress { start: 0, end: 2, done: 1 }).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Continue { end: 2 })));
        for _ in 0..100 {
            if progress_snapshot(&state).0 == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(progress_snapshot(&state).0, 1);
        assert_eq!(worker_snapshot(&state).0.first().unwrap().current_done, 1);
        send_test_frames(&mut client, 0, 2);
        lock(&state).queue_session = true;
        send(&mut client, &Message::Complete { start: 0, end: 2, ok: true, detail: String::new() }).unwrap();
        send(&mut client, &Message::Request).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Wait)));
        lock(&state).final_result = Some(Ok(()));
        send(&mut client, &Message::Request).unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Finished)));
        assert!(server.join().unwrap().is_ok());
        assert_eq!(progress_snapshot(&state).0, 2);
        assert_eq!(worker_snapshot(&state).0.first().unwrap().completed_frames, 2);
        let mut client = TcpStream::connect(address).unwrap();
        let (stream, peer) = listener.accept().unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || serve_worker(stream, peer, &config, &job, &server_state, &AtomicBool::new(false)));
        let mut reader = BufReader::new(client.try_clone().unwrap());
        send(
            &mut client,
            &Message::Hello {
                token: "password".into(),
                name: "test-worker".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut reader), Ok(Message::Ready { .. })));
        assert_eq!(worker_snapshot(&state).0.len(), 1);
        send(&mut client, &Message::Disconnect).unwrap();
        assert!(server.join().unwrap().is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn client_uses_host_selected_composition() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-host-comp-{}-{suffix}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let project_path = dir.join("project.ecproj");
        let mut project = Project::default();
        let comp = Comp::new(64, 64, FrameRate::FPS_60, Tick::from_seconds_f64(1.0));
        let comp_id = project.add_item("Host Choice", Label::None, None, ItemKind::Comp(Arc::new(comp.clone())));
        let media_path = dir.join("source.png");
        std::fs::write(&media_path, b"source fixture").unwrap();
        let footage = Footage { path: media_path.to_string_lossy().into_owned(), kind: FootageKind::Still, ..Footage::default() };
        let footage_id = project.add_item("Source", Label::None, None, ItemKind::Footage(footage));
        let layer = effectcraft_project::build::layer(&mut project, &comp, "Source", LayerSource::Footage { item: footage_id }, (64, 64), Some(comp.duration));
        project.comp_mut(comp_id).unwrap().layers.push(layer);
        std::fs::write(&project_path, project.to_json()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path.clone(),
            cli: project_path,
            output: dir.clone(),
            comp: "Host Choice".into(),
            address: address.to_string(),
            token: "test-password".into(),
            gpu: false,
            range_start: 0,
            range_end: 0,
            chunk_frames: 60,
            max_workers: 1,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        let bundle = build_bundle(&config, &job).unwrap();
        assert_eq!(bundle.files.len(), 1);
        let transferred = Project::from_json(std::str::from_utf8(&bundle.project).unwrap()).unwrap();
        let rewritten = transferred.item(footage_id).unwrap();
        assert!(matches!(&rewritten.kind, ItemKind::Footage(f) if f.path.starts_with("media/asset_")));
        let state = Arc::new(Mutex::new(State {
            chunks: vec![Chunk { start: 0, end: 60, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }],
            dispatch_enabled: true,
            max_workers: 1,
            output: dir.clone(),
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let server_state = state.clone();
        let server_stop = stop.clone();
        let host_config = config.clone();
        let server = thread::spawn(move || {
            let (stream, peer) = listener.accept().unwrap();
            serve_worker(stream, peer, &host_config, &job, &server_state, &server_stop)
        });
        config.comp = "stale client selection".into();
        let client_state = state.clone();
        let client_stop = stop.clone();
        let client = thread::spawn(move || run_worker(config, client_state, client_stop, None));
        for _ in 0..100 {
            if lock(&state).messages.iter().any(|message| message.contains("렌더 준비 완료: Host Choice")) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(lock(&state).messages.iter().any(|message| message.contains("렌더 준비 완료: Host Choice")));
        stop.store(true, Ordering::Relaxed);
        assert!(client.join().unwrap().is_ok());
        assert!(server.join().unwrap().is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn real_cli_renders_from_host_transfer_without_client_project_or_shared_folder() {
        let Some(cli) = std::env::var_os("EFFECTCRAFT_FARM_TEST_CLI").map(PathBuf::from) else { return };
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-transfer-render-{}-{suffix}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([60, 110, 170, 255])).save(&source).unwrap();
        let mut project = Project::default();
        let rate = FrameRate::FPS_60;
        let comp = Comp::new(16, 16, rate, rate.tick_of(12));
        let comp_id = project.add_item("Transfer Test", Label::None, None, ItemKind::Comp(Arc::new(comp.clone())));
        let footage =
            Footage { path: source.to_string_lossy().into_owned(), kind: FootageKind::Still, width: 16, height: 16, has_video: true, ..Footage::default() };
        let footage_id = project.add_item("Source", Label::None, None, ItemKind::Footage(footage));
        let layer = effectcraft_project::build::layer(&mut project, &comp, "Source", LayerSource::Footage { item: footage_id }, (16, 16), Some(comp.duration));
        project.comp_mut(comp_id).unwrap().layers.push(layer);
        let project_path = dir.join("host.ecproj");
        std::fs::write(&project_path, project.to_file_json().unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path,
            cli: cli.clone(),
            output: dir.clone(),
            comp: "Transfer Test".into(),
            address: address.to_string(),
            token: "test-password".into(),
            gpu: true,
            range_start: 0,
            range_end: 12,
            chunk_frames: 12,
            max_workers: 1,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&host).unwrap();
        let state = Arc::new(Mutex::new(State {
            chunks: vec![Chunk { start: 0, end: 12, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }],
            total: 12,
            max_workers: 1,
            dispatch_enabled: true,
            assembly_started: true,
            output: dir.clone(),
            ..State::default()
        }));
        let mut preview_config = host.clone();
        let preview_job = job.clone();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let (stream, peer) = listener.accept().unwrap();
            serve_worker(stream, peer, &host, &job, &server_state, &AtomicBool::new(false))
        });
        let client = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: dir.join("missing-client.ecproj"),
            cli,
            output: dir.join("missing-shared-folder"),
            comp: "stale".into(),
            address: address.to_string(),
            token: "test-password".into(),
            gpu: true,
            range_start: 0,
            range_end: 0,
            chunk_frames: 1,
            max_workers: 1,
            final_video: dir.join("unused.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        assert!(run_worker(client, state.clone(), Arc::new(AtomicBool::new(false)), None).is_ok());
        assert!(server.join().unwrap().is_ok());
        assert!(chunk_complete(&dir, 0, 12));
        assert_eq!(worker_snapshot(&state).0.first().unwrap().completed_frames, 12);
        assert_eq!(lock(&state).local_progress, Some((0, 12, 12)));
        assert!(worker_snapshot(&state).0.first().unwrap().profile.contains("RAM"));
        assert!(lock(&state).messages.iter().any(|message| message.contains("임시 프로젝트·소스·프레임 삭제 완료")));
        assert!(worker_snapshot(&state).0.first().unwrap().preview.is_some());
        let preview = render_preview(&preview_config, 1).unwrap();
        validate_preview(&preview.jpeg).unwrap();
        preview_config.output = dir.join("boundary");
        std::fs::create_dir(&preview_config.output).unwrap();
        // The initial scheduler response can shorten the CLI's exact frame range.
        let rendered_end = render_chunk(&preview_config, &preview_job, 0, 2, |_| Ok(1)).unwrap();
        assert_eq!(rendered_end, 1);
        assert!(valid_png(&frame_path(&preview_config.output, 0)));
        assert!(!frame_path(&preview_config.output, 1).exists());
        let started = Instant::now();
        assert!(render_chunk_controlled(&preview_config, &preview_job, 0, 2, Some((started, &AtomicBool::new(false))), |_| Ok(2)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streamed_render_uses_two_workers_and_cleans_up_after_publishing_mp4() {
        let (Some(cli), Some(ffmpeg)) = (std::env::var_os("EFFECTCRAFT_FARM_TEST_CLI"), std::env::var_os("EFFECTCRAFT_FARM_TEST_FFMPEG")) else {
            return;
        };
        let fixture = TempWorkspace::new().unwrap();
        let project_path = fixture.root.join("scene.ecproj");
        let mut project = Project::default();
        let rate = FrameRate::new(30_000, 1001);
        project.add_item("Stream", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(320, 180, rate, rate.tick_of(280)))));
        std::fs::write(&project_path, project.to_file_json().unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = Config {
            engine: EngineVersion { installed: "0.27.0".into(), latest: None },
            project: project_path.clone(),
            cli: cli.into(),
            output: PathBuf::new(),
            comp: "Stream".into(),
            address: listener.local_addr().unwrap().to_string(),
            token: "test-password".into(),
            gpu: false,
            range_start: 7,
            range_end: 280,
            chunk_frames: 64,
            max_workers: 2,
            final_video: fixture.root.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions { automatic: false, ffmpeg: ffmpeg.to_string_lossy().into_owned(), audio: false, ..RenderOptions::default() },
        };
        let original = std::fs::read(&project_path).unwrap();
        let mut job = read_job(&config).unwrap();
        job.output = managed_output(&project_path, &Manifest::from(&job)).unwrap();
        let guard = Arc::new(lock_output(&job.output).unwrap());
        job.output_guard = Arc::downgrade(&guard);
        prepare_output(&job).unwrap();
        std::fs::write(job.output.join("frame_00007.worker_2.partial"), b"old partial").unwrap();
        std::fs::write(job.output.join("keep.txt"), b"unrelated").unwrap();
        prepare_output(&job).unwrap();
        assert!(!job.output.join("frame_00007.worker_2.partial").exists());
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        initialize_coordinator_state(&state, &config, &job, || partition_frames(&job.output, job.start, job.end, config.chunk_frames, |_| true)).unwrap();
        let servers = thread::spawn({
            let (config, job, state, stop) = (config.clone(), job.clone(), state.clone(), stop.clone());
            move || {
                let workers: Vec<_> = (1..=2)
                    .map(|index| {
                        let (socket, peer) = listener.accept().unwrap();
                        let peer = SocketAddr::new(format!("127.0.0.{index}").parse().unwrap(), peer.port());
                        let (config, job, state, stop) = (config.clone(), job.clone(), state.clone(), stop.clone());
                        thread::spawn(move || serve_worker(socket, peer, &config, &job, &state, &stop))
                    })
                    .collect();
                for worker in workers {
                    worker.join().unwrap().unwrap();
                }
            }
        });
        let clients: Vec<_> = (0..2)
            .map(|_| {
                let (config, stop) = (config.clone(), stop.clone());
                thread::spawn(move || run_worker(config, Arc::new(Mutex::new(State::default())), stop, None))
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(45);
        while lock(&state).workers < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&state).workers, 2);
        begin_render(&config, &job, &state, &stop);
        let mut encoded_during_render = false;
        while lock(&state).final_result.is_none() && Instant::now() < deadline {
            let s = lock(&state);
            let received = s.worker_info.values().map(|worker| worker.completed_frames).sum::<i64>();
            encoded_during_render |= s.stream_window.is_some_and(|(next, _)| next > job.start && received < job.end - job.start);
            drop(s);
            thread::sleep(Duration::from_millis(10));
        }
        let s = lock(&state);
        let result = s.final_result.clone();
        if result.is_none() {
            stop.store(true, Ordering::Relaxed);
        }
        assert_eq!(result, Some(Ok(())), "{:?}", s.messages);
        assert!(encoded_during_render);
        assert!(s.worker_info.values().all(|info| info.completed_frames > 0));
        drop(s);
        for client in clients {
            client.join().unwrap().unwrap();
        }
        servers.join().unwrap();
        drop(guard);
        assert_eq!(original, std::fs::read(&project_path).unwrap());
        assert!(!std::fs::read_dir(&fixture.root).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with("effectcraft-farm-worker-")));
        assert_eq!(std::fs::read(job.output.join("keep.txt")).unwrap(), b"unrelated");
        assert!(!job.output.join("effectcraft-farm.json").exists());
        assert!(!std::fs::read_dir(&job.output).unwrap().any(|entry| entry.unwrap().path().extension().is_some_and(|ext| ext == "png")));
        #[cfg(windows)]
        assert!(!job.output.join("render.lock").exists());
        assert!(preview_video(Path::new(&ffmpeg), &config.final_video, job.end - 1, job.start, rate).is_ok());
    }

    #[test]
    fn host_caps_simultaneous_workers_and_assigns_next_client() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-multi-{}-{suffix}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut project = Project::default();
        project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(2, 2, FrameRate::FPS_60, FrameRate::FPS_60.tick_of(4)))));
        let project_path = dir.join("source.ecproj");
        std::fs::write(&project_path, project.to_json()).unwrap();
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path,
            cli: std::env::current_exe().unwrap(),
            output: dir.clone(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "password".into(),
            gpu: false,
            range_start: 0,
            range_end: 4,
            chunk_frames: 2,
            max_workers: 1,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        let state = Arc::new(Mutex::new(State {
            chunks: vec![
                Chunk { start: 0, end: 2, status: ChunkStatus::Pending, attempts: 0, worker: String::new() },
                Chunk { start: 2, end: 4, status: ChunkStatus::Pending, attempts: 0, worker: String::new() },
            ],
            total: 4,
            output: dir.clone(),
            max_workers: 1,
            dispatch_enabled: true,
            assembly_started: true,
            ..State::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let mut handles = Vec::new();
            for index in 0..2 {
                let (stream, peer) = listener.accept().unwrap();
                let ip = if index == 0 { "127.0.0.1" } else { "127.0.0.2" }.parse().unwrap();
                let peer = SocketAddr::new(ip, peer.port());
                let config = config.clone();
                let job = job.clone();
                let state = server_state.clone();
                handles.push(thread::spawn(move || serve_worker(stream, peer, &config, &job, &state, &AtomicBool::new(false))));
            }
            handles.into_iter().all(|handle| handle.join().unwrap().is_ok())
        });
        let mut first = TcpStream::connect(address).unwrap();
        first.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut first_reader = BufReader::new(first.try_clone().unwrap());
        send(
            &mut first,
            &Message::Hello {
                token: "password".into(),
                name: "first".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut first_reader), Ok(Message::Ready { comp, .. }) if comp == "Test"));
        send(&mut first, &Message::Request).unwrap();
        receive_test_bundle(&mut first_reader);
        send(&mut first, &Message::Request).unwrap();
        assert!(matches!(receive(&mut first_reader), Ok(Message::Assign { start: 0, end: 2, .. })));
        let mut second = TcpStream::connect(address).unwrap();
        second.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut second_reader = BufReader::new(second.try_clone().unwrap());
        send(
            &mut second,
            &Message::Hello {
                token: "password".into(),
                name: "second".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut second_reader), Ok(Message::Ready { comp, .. }) if comp == "Test"));
        send(&mut second, &Message::Request).unwrap();
        assert!(matches!(receive(&mut second_reader), Ok(Message::Wait)));
        send_test_frames(&mut first, 0, 2);
        send(&mut first, &Message::Complete { start: 0, end: 2, ok: true, detail: String::new() }).unwrap();
        for _ in 0..100 {
            if lock(&state).chunks.first().is_some_and(|chunk| chunk.status == ChunkStatus::Done) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(lock(&state).chunks.first().is_some_and(|chunk| chunk.status == ChunkStatus::Done));
        send(&mut second, &Message::Request).unwrap();
        receive_test_bundle(&mut second_reader);
        send(&mut second, &Message::Request).unwrap();
        assert!(matches!(receive(&mut second_reader), Ok(Message::Assign { start: 2, end: 4, .. })));
        send(&mut first, &Message::Request).unwrap();
        assert!(matches!(receive(&mut first_reader), Ok(Message::Wait)));
        send_test_frames(&mut second, 2, 4);
        send(&mut second, &Message::Complete { start: 2, end: 4, ok: true, detail: String::new() }).unwrap();
        for _ in 0..100 {
            if lock(&state).chunks.get(1).is_some_and(|chunk| chunk.status == ChunkStatus::Done) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(lock(&state).chunks.get(1).is_some_and(|chunk| chunk.status == ChunkStatus::Done));
        send(&mut first, &Message::Request).unwrap();
        assert!(matches!(receive(&mut first_reader), Ok(Message::Finished)));
        send(&mut second, &Message::Request).unwrap();
        assert!(matches!(receive(&mut second_reader), Ok(Message::Finished)));
        assert!(server.join().unwrap());
        assert_eq!(progress_snapshot(&state).0, 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn idle_worker_shares_running_tail_and_receives_live_preview() {
        let workspace = TempWorkspace::new().unwrap();
        let dir = workspace.root.clone();
        let mut project = Project::default();
        project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(2, 2, FrameRate::FPS_60, FrameRate::FPS_60.tick_of(10)))));
        let source = dir.join("source.ecproj");
        std::fs::write(&source, project.to_json()).unwrap();
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: source,
            cli: std::env::current_exe().unwrap(),
            output: dir.clone(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "password".into(),
            gpu: false,
            range_start: 0,
            range_end: 10,
            chunk_frames: 10,
            max_workers: 2,
            final_video: dir.join("final.mp4"),
            disabled_workers: vec![],
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        let state = Arc::new(Mutex::new(State {
            chunks: vec![Chunk { start: 0, end: 10, status: ChunkStatus::Pending, attempts: 0, worker: String::new() }],
            total: 10,
            output: dir.clone(),
            max_workers: 2,
            dispatch_enabled: true,
            assembly_started: true,
            ..State::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_state = state.clone();
        let server = thread::spawn(move || {
            let mut handles = Vec::new();
            for index in 1..=2 {
                let (stream, peer) = listener.accept().unwrap();
                let peer = SocketAddr::new(format!("127.0.0.{index}").parse().unwrap(), peer.port());
                let config = config.clone();
                let job = job.clone();
                let state = server_state.clone();
                handles.push(thread::spawn(move || serve_worker(stream, peer, &config, &job, &state, &AtomicBool::new(false))));
            }
            handles.into_iter().all(|h| h.join().unwrap().is_ok())
        });
        let mut first = TcpStream::connect(address).unwrap();
        first.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut a = BufReader::new(first.try_clone().unwrap());
        send(
            &mut first,
            &Message::Hello {
                token: "password".into(),
                name: "slow".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut a), Ok(Message::Ready { .. })));
        send(&mut first, &Message::Request).unwrap();
        receive_test_bundle(&mut a);
        send(&mut first, &Message::Request).unwrap();
        assert!(matches!(receive(&mut a), Ok(Message::Assign { start: 0, end: 10, .. })));

        let mut second = TcpStream::connect(address).unwrap();
        second.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut b = BufReader::new(second.try_clone().unwrap());
        send(
            &mut second,
            &Message::Hello {
                token: "password".into(),
                name: "helper".into(),
                protocol: PROTOCOL_VERSION,
                engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            },
        )
        .unwrap();
        assert!(matches!(receive(&mut b), Ok(Message::Ready { .. })));
        send(&mut second, &Message::Request).unwrap();
        receive_test_bundle(&mut b);
        send(&mut second, &Message::Request).unwrap();
        assert!(matches!(receive(&mut b), Ok(Message::Wait)));

        send(&mut first, &Message::Progress { start: 0, end: 10, done: 2 }).unwrap();
        assert!(matches!(receive(&mut a), Ok(Message::Continue { end: 6 })));
        let preview_path = dir.join("preview.png");
        image::RgbImage::from_pixel(16, 16, image::Rgb([50, 100, 150])).save(&preview_path).unwrap();
        let preview = make_preview(&preview_path, 1).unwrap();
        send(&mut first, &Message::Preview { frame: 1, len: preview.jpeg.len() }).unwrap();
        first.write_all(&preview.jpeg).unwrap();
        // A second progress acknowledgement ensures the preview was consumed.
        send(&mut first, &Message::Progress { start: 0, end: 6, done: 2 }).unwrap();
        assert!(matches!(receive(&mut a), Ok(Message::Continue { end: 6 })));
        assert!(lock(&state).worker_info.values().any(|w| w.preview.as_ref().is_some_and(|p| p.frame == 1)));
        send(&mut second, &Message::Request).unwrap();
        assert!(matches!(receive(&mut b), Ok(Message::Assign { start: 6, end: 10, .. })));
        send_test_frames(&mut first, 0, 6);
        send(&mut first, &Message::Complete { start: 0, end: 6, ok: true, detail: String::new() }).unwrap();
        send_test_frames(&mut second, 6, 10);
        send(&mut second, &Message::Complete { start: 6, end: 10, ok: true, detail: String::new() }).unwrap();
        send(&mut first, &Message::Disconnect).unwrap();
        send(&mut second, &Message::Disconnect).unwrap();
        assert!(server.join().unwrap());
        assert_eq!(progress_snapshot(&state).0, 10);
        assert!(chunk_complete(&dir, 0, 10));
        assert!(lock(&state).messages.iter().any(|m| m.contains("대기 PC에 재분배")));
    }

    #[test]
    fn resume_preserves_partial_chunks_and_draft_cannot_mix_with_best() {
        let workspace = TempWorkspace::new().unwrap();
        for frame in [2, 3, 6] {
            image::RgbImage::new(2, 2).save(frame_path(&workspace.root, frame)).unwrap();
        }
        let chunks = partition_frames(&workspace.root, 2, 8, 4, |_| true).unwrap();
        assert_eq!(chunks.iter().filter(|c| c.status == ChunkStatus::Done).map(|c| c.end - c.start).sum::<i64>(), 3);
        assert_eq!(chunks.first().unwrap().start, 2);
        assert_eq!(chunks.last().unwrap().end, 8);
        for pair in chunks.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        let mut state = State { chunks, ..State::default() };
        retain_received_prefix(&mut state, 4, 6, 1);
        assert!(state.chunks.iter().any(|c| c.start == 4 && c.end == 5 && c.status == ChunkStatus::Done));
        assert!(state.chunks.iter().any(|c| c.start == 5 && c.end == 6 && c.status == ChunkStatus::Pending));
        let job = Job {
            output_guard: Default::default(),
            draft: false,
            hash: "test".into(),
            comp: "Test".into(),
            rate: FrameRate::FPS_60,
            total: 8,
            start: 2,
            end: 8,
            width: 2,
            height: 2,
            output: workspace.root.clone(),
        };
        let best = Manifest::from(&job);
        let draft = Manifest::from(&Job { draft: true, ..job });
        assert!(best != draft);
    }

    #[test]
    fn assembly_preserves_original_audio_and_uses_rendered_frames() {
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("effectcraft-farm-assembly-{}-{suffix}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let audio_path = dir.join("silence.wav");
        let pcm = vec![0u8; 48_000 * 4];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36_u32 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&48_000_u32.to_le_bytes());
        wav.extend_from_slice(&192_000_u32.to_le_bytes());
        wav.extend_from_slice(&4_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        std::fs::write(&audio_path, wav).unwrap();
        let mut project = Project::default();
        let rate = FrameRate::new(4, 1);
        let duration = Tick::from_seconds_f64(1.0);
        let comp_id = project.add_item("Test", Label::None, None, ItemKind::Comp(Arc::new(Comp::new(64, 64, rate, duration))));
        let audio = Footage { path: audio_path.to_string_lossy().into_owned(), kind: FootageKind::Audio, duration, has_audio: true, ..Footage::default() };
        let audio_id = project.add_item("Audio", Label::None, None, ItemKind::Footage(audio));
        let comp = project.comp(comp_id).unwrap().clone();
        let audio_layer = effectcraft_project::build::layer(&mut project, &comp, "Audio", LayerSource::Footage { item: audio_id }, (0, 0), Some(duration));
        project.comp_mut(comp_id).unwrap().layers.push(audio_layer);
        let project_path = dir.join("source.ecproj");
        std::fs::write(&project_path, project.to_file_json().unwrap()).unwrap();
        for frame in 0..4 {
            let pixels = image::RgbaImage::from_pixel(64, 64, image::Rgba([frame as u8 * 40, 30, 80, 255]));
            pixels.save(frame_path(&dir, frame)).unwrap();
        }
        let cli = std::env::var_os("EFFECTCRAFT_FARM_TEST_CLI").map(PathBuf::from).unwrap_or_else(|| std::env::current_exe().unwrap());
        let config = Config {
            engine: EngineVersion { installed: "0.23.1".into(), latest: None },
            project: project_path,
            cli,
            output: dir.clone(),
            comp: "Test".into(),
            address: "127.0.0.1:0".into(),
            token: "password".into(),
            gpu: false,
            range_start: 1,
            range_end: 3,
            chunk_frames: 2,
            max_workers: 2,
            final_video: dir.join("final.mp4"),
            disabled_workers: Vec::new(),
            render: RenderOptions::default(),
        };
        let job = read_job(&config).unwrap();
        let assembled = assembly_project(&config, &job).unwrap();
        let assembled_comp = assembled.comp(comp_id).unwrap();
        assert_eq!(assembled_comp.layers.len(), 2);
        assert!(assembled_comp.layers.first().unwrap().switches.video);
        assert!(!assembled_comp.layers.first().unwrap().switches.audio);
        assert_eq!(assembled_comp.layers.first().unwrap().start_time, rate.tick_of(1));
        assert_eq!(assembled_comp.layers.first().unwrap().out_point, rate.tick_of(3));
        assert!(!assembled_comp.layers.get(1).unwrap().switches.video);
        assert!(assembled_comp.layers.get(1).unwrap().switches.audio);
        if std::env::var_os("EFFECTCRAFT_FARM_TEST_CLI").is_some() {
            assemble_final(&config, &job, &Arc::new(Mutex::new(State::default()))).unwrap();
            assert!(std::fs::metadata(&config.final_video).unwrap().len() > 128);
            let legacy = Config { final_video: dir.join("legacy.mp4"), ..config };
            assemble_legacy(&legacy, &job).unwrap();
            assert!(std::fs::metadata(&legacy.final_video).unwrap().len() > 128);
        }
        if std::env::var_os("EFFECTCRAFT_FARM_KEEP_TEST_OUTPUT").is_some() {
            eprintln!("test output: {}", dir.display());
        } else {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
