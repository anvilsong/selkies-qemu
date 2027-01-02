//! Opt-in Tier 1 QEMU Agent Checkpoints / "Time Machine" (`CHECKPOINTS_ENABLED`).
//!
//! Uses `selkies-qemu`'s existing live [`QmpClient`] connection — NO arbitrary
//! QMP passthrough, NO guest agent required:
//! - Live compatibility discovery (`query-status`, `query-commands`,
//!   `query-block`, `qom-list`, `query-migrate`, `query-jobs`) surfacing exact
//!   actionable blockers (`writable_raw_disk`, `writable_raw_pflash`,
//!   `no_qcow2_os_disk`, `ivshmem_attached`, `virtiofs_attached`,
//!   `vfio_attached`, `virtio_sound_attached`, `virtio_gpu_gl_attached`,
//!   `hv_passthrough_cpu`, `migration_blocked`, `qmp_unavailable`).
//! - Async QMP `snapshot-save` / `snapshot-load` / `snapshot-delete` with
//!   server-generated tags (`sq_<id>`), `150 ms` `query-jobs` polling,
//!   `job-dismiss`, and durable `checkpoints.json` manifest.
//! - Per-VM operation gate (`423 Locked`), `vm_generation` monotonic counter
//!   (`409 Conflict` on stale restore), irreversible-action confirmation gate,
//!   HID key release before save, serial bootstrap reset on restore, and
//!   bounded unpinned auto-pruning.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{RwLock, mpsc};
use tracing::{info, warn};

use crate::config::Config;
use crate::dbus::serial::SerialConsoleManager;
use crate::files_api::available_disk_bytes;
use crate::qmp::{QMP_SNAPSHOT_CMD_TIMEOUT, QmpClient};
use crate::types::InputEvent;

const JOB_POLL_INTERVAL: Duration = Duration::from_millis(150);
const JOB_MAX_WAIT: Duration = Duration::from_secs(300);
const MAX_RETAINED_JOBS: usize = 64;

#[derive(Debug, Clone)]
pub struct CheckpointConfig {
    pub enabled: bool,
    pub state_dir: PathBuf,
    pub max_unpinned: usize,
    pub max_pinned: usize,
    pub min_free_bytes: u64,
    pub auto_prune: bool,
}

impl CheckpointConfig {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            enabled: cfg.checkpoints_enabled,
            state_dir: cfg.checkpoint_state_dir.clone(),
            max_unpinned: cfg.checkpoint_max_unpinned,
            max_pinned: cfg.checkpoint_max_pinned,
            min_free_bytes: cfg.checkpoint_min_free_bytes,
            auto_prune: cfg.checkpoint_auto_prune,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Locked(String),
    InsufficientStorage(String),
    Unavailable(String),
}

impl CheckpointError {
    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::Locked(_) => 423,
            Self::InsufficientStorage(_) => 507,
            Self::Unavailable(_) => 503,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(m)
            | Self::NotFound(m)
            | Self::Conflict(m)
            | Self::Locked(m)
            | Self::InsufficientStorage(m)
            | Self::Unavailable(m) => m,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointMode {
    #[default]
    Full,
    DiskOnly,
}

impl CheckpointMode {
    pub fn from_request(
        mode: Option<&str>,
        disk_only: Option<bool>,
    ) -> Result<Self, CheckpointError> {
        let parsed_mode = match mode.map(str::trim).filter(|m| !m.is_empty()) {
            None => None,
            Some(m) if m.eq_ignore_ascii_case("full") => Some(Self::Full),
            Some(m)
                if m.eq_ignore_ascii_case("disk_only") || m.eq_ignore_ascii_case("disk-only") =>
            {
                Some(Self::DiskOnly)
            }
            Some(other) => {
                return Err(CheckpointError::BadRequest(format!(
                    "unsupported checkpoint mode {other:?} (expected \"full\" or \"disk_only\")"
                )));
            }
        };
        match (parsed_mode, disk_only) {
            (Some(Self::Full), Some(true)) => Err(CheckpointError::BadRequest(
                "conflicting checkpoint mode: mode=\"full\" cannot be combined with disk_only=true"
                    .to_string(),
            )),
            (Some(Self::DiskOnly), Some(false)) => Err(CheckpointError::BadRequest(
                "conflicting checkpoint mode: mode=\"disk_only\" cannot be combined with disk_only=false"
                    .to_string(),
            )),
            (Some(m), _) => Ok(m),
            (None, Some(true)) => Ok(Self::DiskOnly),
            (None, Some(false) | None) => Ok(Self::Full),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::DiskOnly => "disk_only",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: String,
    pub tag: String,
    pub label: String,
    pub pinned: bool,
    pub created_ms: u64,
    #[serde(default)]
    pub mode: CheckpointMode,
    pub vmstate: String,
    pub devices: Vec<String>,
    pub vm_generation: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FullCheckpointCaps {
    pub available: bool,
    pub blockers: Vec<String>,
    pub vmstate: Option<String>,
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskOnlyCaps {
    pub available: bool,
    pub requires_reboot: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointCapabilities {
    pub enabled: bool,
    pub full: FullCheckpointCaps,
    pub disk_only: DiskOnlyCaps,
    pub active_job: Option<String>,
    pub vm_generation: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointListResponse {
    pub vm_generation: u64,
    pub free_bytes: u64,
    pub max_unpinned: usize,
    pub max_pinned: usize,
    pub checkpoints: Vec<CheckpointRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointJobView {
    pub job_id: String,
    pub kind: String,
    pub checkpoint_id: String,
    pub status: String,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clock_sync: Option<String>,
    pub vm_generation: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckpointJobAccepted {
    pub job_id: String,
    pub checkpoint_id: String,
    pub status: String,
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedManifest {
    vm_generation: u64,
    checkpoints: Vec<CheckpointRecord>,
}

struct CheckpointState {
    checkpoints: Vec<CheckpointRecord>,
    jobs: HashMap<String, CheckpointJobView>,
    job_order: VecDeque<String>,
    active_job: Option<String>,
    vmstate_storage_path: Option<PathBuf>,
}

impl CheckpointState {
    fn insert_job(&mut self, job: CheckpointJobView) {
        let jid = job.job_id.clone();
        self.jobs.insert(jid.clone(), job);
        self.job_order.push_back(jid);
        while self.jobs.len() > MAX_RETAINED_JOBS {
            let Some(oldest) = self.job_order.pop_front() else {
                break;
            };
            if self.active_job.as_deref() == Some(oldest.as_str()) {
                self.job_order.push_back(oldest);
                break;
            }
            self.jobs.remove(&oldest);
        }
    }
}

pub struct CheckpointManager {
    cfg: CheckpointConfig,
    qga_socket: Option<PathBuf>,
    qmp: RwLock<Option<Arc<QmpClient>>>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    serial: Option<Arc<SerialConsoleManager>>,
    vm_generation: AtomicU64,
    state: Mutex<CheckpointState>,
}

impl CheckpointManager {
    pub fn new(
        cfg: CheckpointConfig,
        input_tx: Option<mpsc::Sender<InputEvent>>,
        serial: Option<Arc<SerialConsoleManager>>,
    ) -> Self {
        let persisted = load_manifest(&cfg.state_dir);
        let vm_gen = persisted.vm_generation.max(1);
        Self {
            cfg,
            qga_socket: None,
            qmp: RwLock::new(None),
            input_tx,
            serial,
            vm_generation: AtomicU64::new(vm_gen),
            state: Mutex::new(CheckpointState {
                checkpoints: persisted.checkpoints,
                jobs: HashMap::new(),
                job_order: VecDeque::new(),
                active_job: None,
                vmstate_storage_path: None,
            }),
        }
    }

    /// Configures an optional QEMU Guest Agent Unix socket (`QGA_SOCKET`) used
    /// for post-restore guest wall-clock synchronization (`guest-set-time`).
    pub fn with_qga_socket(mut self, qga_socket: Option<PathBuf>) -> Self {
        self.qga_socket = qga_socket;
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.cfg.enabled
    }

    pub fn vm_generation(&self) -> u64 {
        self.vm_generation.load(Ordering::Acquire)
    }

    /// Installs or clears the live [`QmpClient`] shared by `dbus/display.rs`.
    pub async fn set_qmp(&self, client: Option<Arc<QmpClient>>) {
        let mut w = self.qmp.write().await;
        *w = client;
    }

    fn persist_locked(&self, checkpoints: &[CheckpointRecord]) {
        let manifest = PersistedManifest {
            vm_generation: self.vm_generation(),
            checkpoints: checkpoints.to_vec(),
        };
        if let Err(err) = save_manifest(&self.cfg.state_dir, &manifest) {
            warn!(target: "checkpoints", err = %err, "failed to persist checkpoints.json");
        }
    }

    fn free_bytes_for_path(&self, path: Option<&Path>) -> Result<u64, String> {
        let target = path
            .and_then(|p| if p.is_dir() { Some(p) } else { p.parent() })
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(self.cfg.state_dir.as_path());
        available_disk_bytes(target)
            .ok_or_else(|| format!("statvfs unavailable for {}", target.display()))
    }

    fn free_bytes(&self) -> u64 {
        let storage_path = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .vmstate_storage_path
            .clone();
        self.free_bytes_for_path(storage_path.as_deref())
            .unwrap_or(0)
    }

    /// Queries QEMU live via QMP to discover writable `qcow2` nodes and any
    /// device/format blockers preventing Tier 1 `snapshot-save` or `disk_only`
    /// internal `qcow2` snapshots.
    pub async fn discover_capabilities(&self) -> CheckpointCapabilities {
        self.discover_capabilities_inner().await.0
    }

    async fn discover_capabilities_inner(&self) -> (CheckpointCapabilities, bool) {
        let active_job = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_job
            .clone();
        let vm_generation = self.vm_generation();
        let free_bytes = self.free_bytes();

        let qmp = self.qmp.read().await.clone();
        let Some(qmp) = qmp else {
            return (
                CheckpointCapabilities {
                    enabled: self.cfg.enabled,
                    full: FullCheckpointCaps {
                        available: false,
                        blockers: vec!["qmp_unavailable".to_string()],
                        vmstate: None,
                        devices: Vec::new(),
                    },
                    disk_only: DiskOnlyCaps {
                        available: false,
                        requires_reboot: true,
                        blockers: vec!["qmp_unavailable".to_string()],
                        devices: Vec::new(),
                    },
                    active_job,
                    vm_generation,
                    free_bytes,
                },
                false,
            );
        };

        let mut blockers = Vec::new();
        let mut disk_only_blockers = Vec::new();
        let mut devices = Vec::new();
        let mut vmstate: Option<String> = None;
        let mut vmstate_file: Option<PathBuf> = None;

        // 1. Check snapshot-* and disk-only blockdev-snapshot QMP commands exist.
        let commands = qmp.cmd("query-commands", None).await.unwrap_or(Value::Null);
        let has_cmd = |name: &str| -> bool {
            commands
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .any(|item| item.get("name").and_then(Value::as_str) == Some(name))
                })
                .unwrap_or(false)
        };
        if !(has_cmd("snapshot-save") && has_cmd("snapshot-load") && has_cmd("snapshot-delete")) {
            blockers.push("snapshot_commands_unsupported".to_string());
        }
        if !has_cmd("blockdev-snapshot-internal-sync") {
            disk_only_blockers.push("blockdev_snapshot_unsupported".to_string());
        }
        let has_transaction = has_cmd("transaction");

        // 2. Inspect writable guest-visible block nodes via `query-block`.
        let blocks = qmp.cmd("query-block", None).await.unwrap_or(Value::Null);

        if let Some(arr) = blocks.as_array() {
            for blk in arr {
                let dev_name = blk.get("device").and_then(Value::as_str).unwrap_or("");
                let qdev = blk.get("qdev").and_then(Value::as_str).unwrap_or("");
                let Some(inserted) = blk.get("inserted").and_then(Value::as_object) else {
                    continue;
                };
                let ro = inserted.get("ro").and_then(Value::as_bool).unwrap_or(false);
                if ro {
                    continue;
                }
                let drv = inserted.get("drv").and_then(Value::as_str).unwrap_or("");
                let node_name = inserted
                    .get("node-name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let file_basename = inserted
                    .get("file")
                    .and_then(Value::as_str)
                    .and_then(|f| Path::new(f).file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let is_pflash = dev_name.starts_with("pflash")
                    || dev_name.contains("pflash")
                    || qdev.contains("pflash")
                    || qdev.contains("system.flash")
                    || dev_name.contains("vars")
                    || file_basename.ends_with(".vars")
                    || file_basename.contains("OVMF_VARS")
                    || file_basename.contains("NVRAM")
                    || file_basename.contains("nvram");

                if drv == "qcow2" && !node_name.is_empty() {
                    if !devices.iter().any(|d| d == node_name) {
                        devices.push(node_name.to_string());
                    }
                    if vmstate.is_none() && !is_pflash {
                        vmstate = Some(node_name.to_string());
                        let file_path =
                            inserted.get("file").and_then(Value::as_str).or_else(|| {
                                inserted
                                    .get("image")
                                    .and_then(|img| img.get("filename"))
                                    .and_then(Value::as_str)
                            });
                        if let Some(fp) = file_path
                            && !fp.is_empty()
                        {
                            vmstate_file = Some(PathBuf::from(fp));
                        }
                    }
                } else if drv == "raw" {
                    let b = if is_pflash {
                        "writable_raw_pflash"
                    } else {
                        "writable_raw_disk"
                    };
                    if !blockers.iter().any(|x| x == b) {
                        blockers.push(b.to_string());
                    }
                }
            }
        }
        // Never fall back to selecting a pflash NVRAM node as `vmstate`: require a
        // non-pflash writable qcow2 OS disk to host the VM RAM state cleanly (T2-06).
        let has_writable_raw_disk = blockers.iter().any(|b| b == "writable_raw_disk");
        if has_writable_raw_disk {
            disk_only_blockers.push("writable_raw_disk".to_string());
        }
        if devices.is_empty() && !has_writable_raw_disk {
            blockers.push("no_writable_qcow2_disk".to_string());
            disk_only_blockers.push("no_writable_qcow2_disk".to_string());
        } else if vmstate.is_none() && !has_writable_raw_disk {
            blockers.push("no_qcow2_os_disk".to_string());
            disk_only_blockers.push("no_qcow2_os_disk".to_string());
        }

        // 3. Check `/machine/peripheral`, `/machine/peripheral-anon`, and
        //    `/machine/unattached` QOM trees so named, anonymous, and
        //    machine-attached non-migratable devices cannot bypass blocker checks (T2-07).
        for qom_path in [
            "/machine/peripheral",
            "/machine/peripheral-anon",
            "/machine/unattached",
        ] {
            let mut qom_args = Map::new();
            qom_args.insert("path".to_string(), Value::String(qom_path.to_string()));
            if let Ok(Value::Array(items)) = qmp.cmd("qom-list", Some(qom_args)).await {
                for item in items {
                    let ty = item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if ty.contains("ivshmem") && !blockers.iter().any(|b| b == "ivshmem_attached") {
                        blockers.push("ivshmem_attached".to_string());
                    }
                    if ty.contains("vhost-user-fs")
                        && !blockers.iter().any(|b| b == "virtiofs_attached")
                    {
                        blockers.push("virtiofs_attached".to_string());
                    }
                    if ty.contains("vfio") && !blockers.iter().any(|b| b == "vfio_attached") {
                        blockers.push("vfio_attached".to_string());
                    }
                    if (ty.contains("virtio-sound") || ty.contains("vhost-user-snd"))
                        && !blockers
                            .iter()
                            .any(|b| b.starts_with("virtio_sound_attached"))
                    {
                        blockers.push(
                            "virtio_sound_attached: non-migratable virtio-sound audio device blocks QEMU snapshots; replace with migratable ich9-intel-hda or usb-audio"
                                .to_string(),
                        );
                    }
                    if (ty.contains("virtio-gpu-gl")
                        || ty.contains("virtio-vga-gl")
                        || ty.contains("virtio-gpu-rutabaga")
                        || ty.contains("vhost-user-gpu")
                        || ty.contains("vhost-user-vga"))
                        && !blockers
                            .iter()
                            .any(|b| b.starts_with("virtio_gpu_gl_attached"))
                    {
                        blockers.push(
                            "virtio_gpu_gl_attached: non-migratable 3D/GL GPU device blocks QEMU snapshots; use virtio-gpu-pci or virtio-vga for checkpointable VMs"
                                .to_string(),
                        );
                    }
                }
            }
        }

        // 4. Best-effort pre-flight probe of the first vCPU for `hv-passthrough`
        //    (x86 Hyper-V enlightenment passthrough blocks QEMU migration/snapshots).
        //    Fail-open on `PropertyNotFound` / `GenericError` / non-Hyper-V VMs.
        if let Ok(Value::Array(cpus)) = qmp.query_cpus_fast().await
            && let Some(qom_path) = cpus
                .first()
                .and_then(|cpu| cpu.get("qom-path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
            && let Ok(Value::Bool(true)) = qmp.qom_get(qom_path, "hv-passthrough").await
            && !blockers.iter().any(|b| b.starts_with("hv_passthrough_cpu"))
        {
            blockers.push(
                "hv_passthrough_cpu: vCPU has 'hv-passthrough' enabled which blocks QEMU migration/snapshots; replace with explicit Hyper-V flags (e.g. hv_relaxed,hv_vapic,hv_spinlocks=0x1fff)".to_string(),
            );
        }

        // 5. Best-effort pre-flight probe of QEMU `query-migrate` `blocked-reasons`
        //    (catches active `migrate_add_blocker()` entries such as `invtsc`,
        //    `virtio-gpu-gl`, `vfio`, or future non-migratable devices).
        if let Ok(Value::Object(mig)) = qmp.cmd("query-migrate", None).await
            && let Some(Value::Array(reasons)) = mig.get("blocked-reasons")
        {
            for reason in reasons.iter().filter_map(Value::as_str) {
                let clean = reason.trim();
                if clean.is_empty() {
                    continue;
                }
                let lower = clean.to_ascii_lowercase();
                let already_covered = (lower.contains("hv-passthrough")
                    && blockers.iter().any(|b| b.starts_with("hv_passthrough_cpu")))
                    || ((lower.contains("virtio-sound") || lower.contains("vhost-user-snd"))
                        && blockers
                            .iter()
                            .any(|b| b.starts_with("virtio_sound_attached")))
                    || ((lower.contains("virtio-gpu-gl")
                        || lower.contains("virtio-vga-gl")
                        || lower.contains("virtio-gpu-rutabaga")
                        || lower.contains("vhost-user-gpu"))
                        && blockers
                            .iter()
                            .any(|b| b.starts_with("virtio_gpu_gl_attached")));
                if already_covered {
                    continue;
                }
                let entry = format!("migration_blocked: {clean}");
                if !blockers.iter().any(|b| b == &entry) {
                    blockers.push(entry);
                }
            }
        }

        if let Some(path) = vmstate_file.clone() {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.vmstate_storage_path = Some(path);
        }
        let free_bytes = self
            .free_bytes_for_path(vmstate_file.as_deref())
            .unwrap_or(free_bytes);

        let available = blockers.is_empty() && vmstate.is_some() && !devices.is_empty();
        // Disk-only QCOW2 snapshots do not save RAM/device migration state, so
        // non-migratable devices (e.g. virtio-gpu-gl-pci, usb-audio, virtio-sound)
        // never block `disk_only.available`.
        let disk_only_available =
            disk_only_blockers.is_empty() && vmstate.is_some() && !devices.is_empty();
        let disk_only_devices = if disk_only_available {
            devices.clone()
        } else {
            Vec::new()
        };
        (
            CheckpointCapabilities {
                enabled: self.cfg.enabled,
                full: FullCheckpointCaps {
                    available,
                    blockers,
                    vmstate,
                    devices,
                },
                disk_only: DiskOnlyCaps {
                    available: disk_only_available,
                    requires_reboot: true,
                    blockers: disk_only_blockers,
                    devices: disk_only_devices,
                },
                active_job,
                vm_generation,
                free_bytes,
            },
            has_transaction,
        )
    }

    pub fn list(&self) -> CheckpointListResponse {
        let (checkpoints, storage_path) = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.checkpoints.clone(),
                guard.vmstate_storage_path.clone(),
            )
        };
        CheckpointListResponse {
            vm_generation: self.vm_generation(),
            free_bytes: self
                .free_bytes_for_path(storage_path.as_deref())
                .unwrap_or(0),
            max_unpinned: self.cfg.max_unpinned,
            max_pinned: self.cfg.max_pinned,
            checkpoints,
        }
    }

    pub fn get_job(&self, job_id: &str) -> Result<CheckpointJobView, CheckpointError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.jobs.get(job_id).cloned().ok_or_else(|| {
            CheckpointError::NotFound(format!("checkpoint job {job_id:?} not found"))
        })
    }

    pub fn update_checkpoint(
        &self,
        id: &str,
        label: Option<String>,
        pinned: Option<bool>,
    ) -> Result<CheckpointRecord, CheckpointError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(true) = pinned {
            let currently_pinned = guard
                .checkpoints
                .iter()
                .filter(|c| c.pinned && c.id != id)
                .count();
            if currently_pinned >= self.cfg.max_pinned {
                return Err(CheckpointError::Conflict(format!(
                    "pinned checkpoint limit ({}) reached",
                    self.cfg.max_pinned
                )));
            }
        }
        let Some(rec) = guard.checkpoints.iter_mut().find(|c| c.id == id) else {
            return Err(CheckpointError::NotFound(format!(
                "checkpoint {id:?} not found"
            )));
        };
        if let Some(lbl) = label {
            rec.label = lbl.trim().chars().take(128).collect();
        }
        if let Some(p) = pinned {
            rec.pinned = p;
        }
        let updated = rec.clone();
        self.persist_locked(&guard.checkpoints);
        Ok(updated)
    }

    /// Starts an asynchronous full-state QMP `snapshot-save` job (`202 Accepted`).
    pub async fn start_create(
        self: &Arc<Self>,
        label: Option<String>,
        pinned: bool,
    ) -> Result<CheckpointJobAccepted, CheckpointError> {
        self.start_create_with_mode(label, pinned, CheckpointMode::Full)
            .await
    }

    /// Starts an asynchronous checkpoint save job (`202 Accepted`) in either
    /// [`CheckpointMode::Full`] (QMP `snapshot-save`) or
    /// [`CheckpointMode::DiskOnly`] (QMP `blockdev-snapshot-internal-sync` /
    /// `transaction`, bypassing RAM/device migration blockers).
    pub async fn start_create_with_mode(
        self: &Arc<Self>,
        label: Option<String>,
        pinned: bool,
        mode: CheckpointMode,
    ) -> Result<CheckpointJobAccepted, CheckpointError> {
        let (caps, has_transaction) = self.discover_capabilities_inner().await;
        let (vmstate, devices) = match mode {
            CheckpointMode::Full => {
                if !caps.full.available {
                    return Err(CheckpointError::Conflict(format!(
                        "live full checkpoint unavailable: {}",
                        caps.full.blockers.join(", ")
                    )));
                }
                let vmstate = caps
                    .full
                    .vmstate
                    .ok_or_else(|| CheckpointError::Conflict("no vmstate node".to_string()))?;
                (vmstate, caps.full.devices)
            }
            CheckpointMode::DiskOnly => {
                if !caps.disk_only.available {
                    return Err(CheckpointError::Conflict(format!(
                        "disk-only checkpoint unavailable: {}",
                        caps.disk_only.blockers.join(", ")
                    )));
                }
                (String::new(), caps.disk_only.devices)
            }
        };
        if self.cfg.min_free_bytes > 0 {
            let storage_path = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .vmstate_storage_path
                .clone();
            match self.free_bytes_for_path(storage_path.as_deref()) {
                Ok(free) if free < self.cfg.min_free_bytes => {
                    return Err(CheckpointError::InsufficientStorage(format!(
                        "insufficient free space ({free} B < {} B)",
                        self.cfg.min_free_bytes
                    )));
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(CheckpointError::InsufficientStorage(format!(
                        "unable to verify checkpoint free space (fail-closed): {err}"
                    )));
                }
            }
        }
        let qmp = self
            .qmp
            .read()
            .await
            .clone()
            .ok_or_else(|| CheckpointError::Unavailable("QMP is not connected".to_string()))?;

        let checkpoint_id = random_hex(6);
        let tag = format!("sq_{checkpoint_id}");
        let job_id = format!("job_save_{checkpoint_id}");
        let clean_label: String = label
            .unwrap_or_else(|| format!("Checkpoint {checkpoint_id}"))
            .trim()
            .chars()
            .take(128)
            .collect();

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active_job {
                return Err(CheckpointError::Locked(format!(
                    "checkpoint operation {active:?} is already in progress"
                )));
            }
            if pinned {
                let pinned_count = guard.checkpoints.iter().filter(|c| c.pinned).count();
                if pinned_count >= self.cfg.max_pinned {
                    return Err(CheckpointError::Conflict(format!(
                        "pinned checkpoint limit ({}) reached",
                        self.cfg.max_pinned
                    )));
                }
            }
            guard.active_job = Some(job_id.clone());
            guard.insert_job(CheckpointJobView {
                job_id: job_id.clone(),
                kind: "save".to_string(),
                checkpoint_id: checkpoint_id.clone(),
                status: "running".to_string(),
                error: None,
                warning: None,
                clock_sync: None,
                vm_generation: self.vm_generation(),
            });
        }

        let mgr = Arc::clone(self);
        let jid = job_id.clone();
        let cid = checkpoint_id.clone();
        tokio::spawn(async move {
            // Release any held HID keys/buttons before capturing VM state.
            if mode == CheckpointMode::Full
                && let Some(tx) = mgr.input_tx.as_ref()
            {
                let _ = tx.send(InputEvent::ReleaseAll).await;
            }
            let outcome = match mode {
                CheckpointMode::Full => {
                    let mut args = Map::new();
                    args.insert("job-id".into(), Value::String(jid.clone()));
                    args.insert("tag".into(), Value::String(tag.clone()));
                    args.insert("vmstate".into(), Value::String(vmstate.clone()));
                    args.insert(
                        "devices".into(),
                        Value::Array(devices.iter().cloned().map(Value::String).collect()),
                    );
                    run_qmp_job(&qmp, "snapshot-save", args, &jid).await
                }
                CheckpointMode::DiskOnly => {
                    save_disk_only_snapshot(&qmp, &tag, &devices, has_transaction).await
                }
            };
            let mut prune_candidates: Vec<(String, String, CheckpointMode, Vec<String>)> =
                Vec::new();
            let mut save_succeeded = false;
            {
                let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok(()) => {
                        save_succeeded = true;
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                            .unwrap_or(0);
                        guard.checkpoints.push(CheckpointRecord {
                            id: cid.clone(),
                            tag: tag.clone(),
                            label: clean_label,
                            pinned,
                            created_ms: now_ms,
                            mode,
                            vmstate: vmstate.clone(),
                            devices: devices.clone(),
                            vm_generation: mgr.vm_generation(),
                        });
                        mgr.persist_locked(&guard.checkpoints);
                        if mgr.cfg.auto_prune {
                            let unpinned_count =
                                guard.checkpoints.iter().filter(|c| !c.pinned).count();
                            let excess = unpinned_count.saturating_sub(mgr.cfg.max_unpinned);
                            if excess > 0 {
                                for rec in
                                    guard.checkpoints.iter().filter(|c| !c.pinned).take(excess)
                                {
                                    prune_candidates.push((
                                        rec.id.clone(),
                                        rec.tag.clone(),
                                        rec.mode,
                                        rec.devices.clone(),
                                    ));
                                }
                            }
                        }
                        info!(
                            target: "checkpoints",
                            checkpoint_id = %cid,
                            mode = mode.as_str(),
                            "saved VM checkpoint"
                        );
                    }
                    Err((status, err)) => {
                        if let Some(job) = guard.jobs.get_mut(&jid) {
                            job.status = status;
                            job.error = Some(enrich_snapshot_save_error(err));
                        }
                        guard.active_job = None;
                    }
                }
            }

            if save_succeeded {
                // Run auto-prune INSIDE active_job lock using each pruned checkpoint's own
                // `old_devices` and `old_mode`, and remove from manifest ONLY after QMP delete succeeds (T2-06).
                let mut deleted_ids = Vec::new();
                for (old_id, old_tag, old_mode, old_devices) in prune_candidates {
                    let del_jid = format!("job_prune_{old_id}");
                    match delete_checkpoint_via_qmp(
                        &qmp,
                        old_mode,
                        &old_tag,
                        &old_devices,
                        &del_jid,
                    )
                    .await
                    {
                        Ok(()) => deleted_ids.push(old_id),
                        Err((_, err)) => {
                            warn!(
                                target: "checkpoints",
                                checkpoint_id = %old_id,
                                mode = old_mode.as_str(),
                                err = %err,
                                "auto-prune snapshot delete failed; keeping record in manifest"
                            );
                        }
                    }
                }
                let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
                if !deleted_ids.is_empty() {
                    guard.checkpoints.retain(|c| !deleted_ids.contains(&c.id));
                    mgr.persist_locked(&guard.checkpoints);
                }
                if let Some(job) = guard.jobs.get_mut(&jid) {
                    job.status = "succeeded".to_string();
                }
                guard.active_job = None;
            }
        });

        Ok(CheckpointJobAccepted {
            job_id,
            checkpoint_id,
            status: "running".to_string(),
        })
    }

    /// Starts an asynchronous QMP `snapshot-load` restore job (`202 Accepted`).
    pub async fn start_restore(
        self: &Arc<Self>,
        id: &str,
        confirm_checkpoint_id: &str,
        expected_vm_generation: u64,
        allow_irreversible: bool,
    ) -> Result<CheckpointJobAccepted, CheckpointError> {
        if !allow_irreversible {
            return Err(CheckpointError::BadRequest(
                "restore requires allow_irreversible=true".to_string(),
            ));
        }
        if confirm_checkpoint_id != id {
            return Err(CheckpointError::BadRequest(
                "confirm_checkpoint_id must match checkpoint id".to_string(),
            ));
        }
        let cur_gen = self.vm_generation();
        if expected_vm_generation != cur_gen {
            return Err(CheckpointError::Conflict(format!(
                "stale expected_vm_generation {expected_vm_generation} (current is {cur_gen})"
            )));
        }
        let qmp = self
            .qmp
            .read()
            .await
            .clone()
            .ok_or_else(|| CheckpointError::Unavailable("QMP is not connected".to_string()))?;

        let job_id = format!("job_load_{}", random_hex(6));
        let rec = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active_job {
                return Err(CheckpointError::Locked(format!(
                    "checkpoint operation {active:?} is already in progress"
                )));
            }
            let Some(rec) = guard.checkpoints.iter().find(|c| c.id == id).cloned() else {
                return Err(CheckpointError::NotFound(format!(
                    "checkpoint {id:?} not found"
                )));
            };
            if rec.mode == CheckpointMode::DiskOnly || rec.vmstate.is_empty() {
                return Err(CheckpointError::Conflict(format!(
                    "checkpoint {id:?} is disk-only and requires an offline reboot restore"
                )));
            }
            guard.active_job = Some(job_id.clone());
            guard.insert_job(CheckpointJobView {
                job_id: job_id.clone(),
                kind: "restore".to_string(),
                checkpoint_id: rec.id.clone(),
                status: "running".to_string(),
                error: None,
                warning: None,
                clock_sync: None,
                vm_generation: cur_gen,
            });
            rec
        };

        let mgr = Arc::clone(self);
        let jid = job_id.clone();
        let cid = rec.id.clone();
        tokio::spawn(async move {
            let mut args = Map::new();
            args.insert("job-id".into(), Value::String(jid.clone()));
            args.insert("tag".into(), Value::String(rec.tag.clone()));
            args.insert("vmstate".into(), Value::String(rec.vmstate.clone()));
            args.insert(
                "devices".into(),
                Value::Array(rec.devices.iter().cloned().map(Value::String).collect()),
            );

            let outcome = run_qmp_job(&qmp, "snapshot-load", args, &jid).await;
            let (clock_sync, clock_warning) = if outcome.is_ok() {
                match mgr.qga_socket.as_deref() {
                    Some(sock) => {
                        match crate::qga::sync_guest_clock(sock, crate::qga::QGA_DEFAULT_TIMEOUT)
                            .await
                        {
                            Ok(()) => {
                                info!(
                                    target: "checkpoints",
                                    checkpoint_id = %cid,
                                    qga_socket = %sock.display(),
                                    "post-restore guest clock synced via QGA"
                                );
                                ("synced".to_string(), None)
                            }
                            Err(err) => {
                                warn!(
                                    target: "checkpoints",
                                    checkpoint_id = %cid,
                                    qga_socket = %sock.display(),
                                    err = %err,
                                    "post-restore QGA guest clock sync failed (non-fatal)"
                                );
                                (
                                    "qga_failed".to_string(),
                                    Some(format!("post-restore QGA clock sync failed: {err}")),
                                )
                            }
                        }
                    }
                    None => ("unverified".to_string(), None),
                }
            } else {
                ("unverified".to_string(), None)
            };
            let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
            match outcome {
                Ok(()) => {
                    let new_gen = mgr.vm_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    if let Some(serial) = mgr.serial.as_ref() {
                        // Fence all active serial writer leases + bootstrap state on rollback (T2-09).
                        serial.revoke_all_leases();
                    }
                    mgr.persist_locked(&guard.checkpoints);
                    if let Some(job) = guard.jobs.get_mut(&jid) {
                        job.status = "succeeded".to_string();
                        job.vm_generation = new_gen;
                        job.clock_sync = Some(clock_sync);
                        job.warning = clock_warning;
                    }
                    info!(
                        target: "checkpoints",
                        checkpoint_id = %cid,
                        vm_generation = new_gen,
                        "restored VM checkpoint"
                    );
                }
                Err((status, err)) => {
                    if let Some(job) = guard.jobs.get_mut(&jid) {
                        job.status = status;
                        job.error = Some(err);
                    }
                }
            }
            guard.active_job = None;
        });

        Ok(CheckpointJobAccepted {
            job_id,
            checkpoint_id: id.to_string(),
            status: "running".to_string(),
        })
    }

    /// Starts an asynchronous QMP `snapshot-delete` job (`202 Accepted`).
    pub async fn start_delete(
        self: &Arc<Self>,
        id: &str,
        confirm_checkpoint_id: Option<&str>,
        allow_irreversible: Option<bool>,
    ) -> Result<CheckpointJobAccepted, CheckpointError> {
        if allow_irreversible != Some(true) {
            return Err(CheckpointError::BadRequest(
                "delete requires allow_irreversible=true".to_string(),
            ));
        }
        if confirm_checkpoint_id != Some(id) {
            return Err(CheckpointError::BadRequest(
                "confirm_checkpoint_id must match checkpoint id".to_string(),
            ));
        }
        let qmp = self
            .qmp
            .read()
            .await
            .clone()
            .ok_or_else(|| CheckpointError::Unavailable("QMP is not connected".to_string()))?;

        let job_id = format!("job_del_{}", random_hex(6));
        let rec = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = &guard.active_job {
                return Err(CheckpointError::Locked(format!(
                    "checkpoint operation {active:?} is already in progress"
                )));
            }
            let Some(rec) = guard.checkpoints.iter().find(|c| c.id == id).cloned() else {
                return Err(CheckpointError::NotFound(format!(
                    "checkpoint {id:?} not found"
                )));
            };
            if rec.pinned {
                return Err(CheckpointError::Conflict(format!(
                    "checkpoint {id:?} is pinned; unpin via PATCH before deleting"
                )));
            }
            guard.active_job = Some(job_id.clone());
            guard.insert_job(CheckpointJobView {
                job_id: job_id.clone(),
                kind: "delete".to_string(),
                checkpoint_id: rec.id.clone(),
                status: "running".to_string(),
                error: None,
                warning: None,
                clock_sync: None,
                vm_generation: self.vm_generation(),
            });
            rec
        };

        let mgr = Arc::clone(self);
        let jid = job_id.clone();
        let cid = rec.id.clone();
        tokio::spawn(async move {
            let outcome =
                delete_checkpoint_via_qmp(&qmp, rec.mode, &rec.tag, &rec.devices, &jid).await;
            let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
            match outcome {
                Ok(()) => {
                    guard.checkpoints.retain(|c| c.id != cid);
                    mgr.persist_locked(&guard.checkpoints);
                    if let Some(job) = guard.jobs.get_mut(&jid) {
                        job.status = "succeeded".to_string();
                    }
                    info!(target: "checkpoints", checkpoint_id = %cid, "deleted VM checkpoint");
                }
                Err((status, err)) => {
                    if let Some(job) = guard.jobs.get_mut(&jid) {
                        job.status = status;
                        job.error = Some(err);
                    }
                }
            }
            guard.active_job = None;
        });

        Ok(CheckpointJobAccepted {
            job_id,
            checkpoint_id: id.to_string(),
            status: "running".to_string(),
        })
    }
}

/// Saves an internal disk-only QCOW2 snapshot across `devices` via QMP
/// `transaction` (when multiple devices and supported) or
/// `blockdev-snapshot-internal-sync`, bypassing RAM/device migration checks.
async fn save_disk_only_snapshot(
    qmp: &QmpClient,
    tag: &str,
    devices: &[String],
    has_transaction: bool,
) -> Result<(), (String, String)> {
    if devices.is_empty() {
        return Err((
            "failed".to_string(),
            "no writable qcow2 devices available for disk-only snapshot".to_string(),
        ));
    }
    if devices.len() > 1 && has_transaction {
        let actions: Vec<Value> = devices
            .iter()
            .map(|dev| {
                let mut data = Map::new();
                data.insert("device".into(), Value::String(dev.clone()));
                data.insert("name".into(), Value::String(tag.to_string()));
                let mut act = Map::new();
                act.insert(
                    "type".into(),
                    Value::String("blockdev-snapshot-internal-sync".to_string()),
                );
                act.insert("data".into(), Value::Object(data));
                Value::Object(act)
            })
            .collect();
        let mut args = Map::new();
        args.insert("actions".into(), Value::Array(actions));
        return qmp
            .cmd_with_timeout("transaction", Some(args), QMP_SNAPSHOT_CMD_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|err| ("failed".to_string(), err));
    }
    for dev in devices {
        let mut args = Map::new();
        args.insert("device".into(), Value::String(dev.clone()));
        args.insert("name".into(), Value::String(tag.to_string()));
        qmp.cmd_with_timeout(
            "blockdev-snapshot-internal-sync",
            Some(args),
            QMP_SNAPSHOT_CMD_TIMEOUT,
        )
        .await
        .map_err(|err| ("failed".to_string(), err))?;
    }
    Ok(())
}

/// Deletes a full or disk-only internal QCOW2 snapshot via QMP.
async fn delete_checkpoint_via_qmp(
    qmp: &QmpClient,
    mode: CheckpointMode,
    tag: &str,
    devices: &[String],
    job_id: &str,
) -> Result<(), (String, String)> {
    match mode {
        CheckpointMode::Full => {
            let mut args = Map::new();
            args.insert("job-id".into(), Value::String(job_id.to_string()));
            args.insert("tag".into(), Value::String(tag.to_string()));
            args.insert(
                "devices".into(),
                Value::Array(devices.iter().cloned().map(Value::String).collect()),
            );
            run_qmp_job(qmp, "snapshot-delete", args, job_id).await
        }
        CheckpointMode::DiskOnly => {
            for dev in devices {
                let mut args = Map::new();
                args.insert("device".into(), Value::String(dev.clone()));
                args.insert("name".into(), Value::String(tag.to_string()));
                qmp.cmd_with_timeout(
                    "blockdev-snapshot-delete-internal-sync",
                    Some(args),
                    QMP_SNAPSHOT_CMD_TIMEOUT,
                )
                .await
                .map_err(|err| ("failed".to_string(), err))?;
            }
            Ok(())
        }
    }
}

/// Appends actionable remediation guidance for known QEMU `snapshot-save`
/// runtime migration blockers discovered empirically (e.g. `hv-passthrough`,
/// `virtio-sound`).
fn enrich_snapshot_save_error(err: String) -> String {
    if err.contains("hv-passthrough") || err.contains("hv_passthrough") {
        format!(
            "{err} (hint: replace `hv_passthrough` in QEMU `-cpu` with explicit Hyper-V flags such as `hv_relaxed,hv_vapic,hv_spinlocks=0x1fff`)"
        )
    } else if err.contains("virtio-sound") || err.contains("vhost-user-snd") {
        format!(
            "{err} (hint: replace non-migratable `virtio-sound-pci`/`virtio-sound-device` with migratable `ich9-intel-hda` or `usb-audio`)"
        )
    } else {
        err
    }
}

/// Runs a QMP snapshot job (`snapshot-save`/`snapshot-load`/`snapshot-delete`),
/// polls `query-jobs` every 150 ms until `concluded`, and calls `job-dismiss`.
async fn run_qmp_job(
    qmp: &QmpClient,
    cmd: &str,
    args: Map<String, Value>,
    job_id: &str,
) -> Result<(), (String, String)> {
    if let Err(err) = qmp
        .cmd_with_timeout(cmd, Some(args), QMP_SNAPSHOT_CMD_TIMEOUT)
        .await
    {
        return Err(("failed".to_string(), err));
    }

    let poll_fut = async {
        loop {
            tokio::time::sleep(JOB_POLL_INTERVAL).await;
            let jobs = match qmp.cmd("query-jobs", None).await {
                Ok(v) => v,
                Err(err) => {
                    return Err((
                        "outcome_unknown".to_string(),
                        format!("QMP disconnected while polling {job_id}: {err}"),
                    ));
                }
            };
            let Some(entry) = jobs.as_array().and_then(|arr| {
                arr.iter()
                    .find(|j| j.get("id").and_then(Value::as_str) == Some(job_id))
            }) else {
                // Never treat a vanished job as success; fail closed to outcome_unknown (T2-08).
                return Err((
                    "outcome_unknown".to_string(),
                    format!("QMP job {job_id} vanished before reaching concluded status"),
                ));
            };
            let status = entry
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("running");
            if status == "concluded" {
                let job_err = entry
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut dismiss = Map::new();
                dismiss.insert("id".into(), Value::String(job_id.to_string()));
                let _ = qmp.cmd("job-dismiss", Some(dismiss)).await;
                return match job_err {
                    None => Ok(()),
                    Some(e) => Err(("failed".to_string(), e)),
                };
            }
        }
    };

    tokio::time::timeout(JOB_MAX_WAIT, poll_fut)
        .await
        .unwrap_or_else(|_| {
            Err((
                "outcome_unknown".to_string(),
                format!("timed out waiting for QMP job {job_id}"),
            ))
        })
}

fn load_manifest(state_dir: &Path) -> PersistedManifest {
    let path = state_dir.join("checkpoints.json");
    fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<PersistedManifest>(&raw).ok())
        .unwrap_or_default()
}

fn save_manifest(state_dir: &Path, manifest: &PersistedManifest) -> Result<(), String> {
    fs::create_dir_all(state_dir).map_err(|e| format!("create checkpoint state dir: {e}"))?;
    let tmp = state_dir.join("checkpoints.json.tmp");
    let dst = state_dir.join("checkpoints.json");
    let data =
        serde_json::to_vec_pretty(manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    fs::write(&tmp, data).map_err(|e| format!("write manifest tmp: {e}"))?;
    fs::rename(&tmp, &dst).map_err(|e| format!("rename manifest: {e}"))?;
    Ok(())
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    let _ = getrandom::fill(&mut buf);
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    fn temp_state_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("selkies-ckpt-test-{tag}-{}", random_hex(4)));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    async fn spawn_mock_qmp(raw_disk: bool) -> Arc<QmpClient> {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_sock);
            let _ = reader
                .get_mut()
                .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11,\"minor\":1,\"micro\":1}},\"capabilities\":[]}}\n")
                .await;
            let mut line = String::new();
            let mut active_jobs: Vec<String> = Vec::new();
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = val.get("id").cloned().unwrap_or(Value::Null);
                let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                let ret = match exec {
                    "qmp_capabilities" | "job-dismiss" => {
                        if exec == "job-dismiss"
                            && let Some(jid) = val
                                .get("arguments")
                                .and_then(|a| a.get("id"))
                                .and_then(Value::as_str)
                        {
                            active_jobs.retain(|j| j != jid);
                        }
                        json!({})
                    }
                    "query-commands" => json!([
                        {"name": "snapshot-save"},
                        {"name": "snapshot-load"},
                        {"name": "snapshot-delete"},
                        {"name": "query-jobs"},
                        {"name": "job-dismiss"}
                    ]),
                    "query-named-block-nodes" => json!([]),
                    "query-block" => {
                        let drv = if raw_disk { "raw" } else { "qcow2" };
                        json!([{
                            "device": "virtio0",
                            "inserted": {
                                "ro": false,
                                "drv": drv,
                                "node-name": "drive0"
                            }
                        }])
                    }
                    "qom-list" => json!([]),
                    "snapshot-save" | "snapshot-load" | "snapshot-delete" => {
                        if let Some(jid) = val
                            .get("arguments")
                            .and_then(|a| a.get("job-id"))
                            .and_then(Value::as_str)
                        {
                            active_jobs.push(jid.to_string());
                        }
                        json!({})
                    }
                    "query-jobs" => Value::Array(
                        active_jobs
                            .iter()
                            .map(|jid| json!({"id": jid, "status": "concluded"}))
                            .collect(),
                    ),
                    _ => json!({}),
                };
                let reply = json!({"return": ret, "id": id});
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                if reader.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });
        Arc::new(QmpClient::from_stream(client_sock).await.unwrap())
    }

    #[tokio::test]
    async fn capabilities_detects_raw_disk_blocker_and_qcow2_ready() {
        let dir = temp_state_dir("caps");
        let mgr = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        ));

        let qmp_raw = spawn_mock_qmp(true).await;
        mgr.set_qmp(Some(qmp_raw)).await;
        let caps_raw = mgr.discover_capabilities().await;
        assert!(!caps_raw.full.available);
        assert!(
            caps_raw
                .full
                .blockers
                .iter()
                .any(|b| b == "writable_raw_disk")
        );

        let qmp_qcow2 = spawn_mock_qmp(false).await;
        mgr.set_qmp(Some(qmp_qcow2)).await;
        let caps_ok = mgr.discover_capabilities().await;
        assert!(caps_ok.full.available);
        assert_eq!(caps_ok.full.vmstate.as_deref(), Some("drive0"));
        assert_eq!(caps_ok.full.devices, vec!["drive0".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_auto_prune_stale_generation_409_restore_and_delete() {
        let dir = temp_state_dir("lifecycle");
        let mgr = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 2,
                max_pinned: 2,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        ));
        mgr.set_qmp(Some(spawn_mock_qmp(false).await)).await;

        // Save 3 unpinned checkpoints -> oldest auto-pruned down to max_unpinned=2.
        let mut last_id = String::new();
        for i in 1..=3 {
            let acc = mgr
                .start_create(Some(format!("step-{i}")), false)
                .await
                .unwrap();
            last_id = acc.checkpoint_id.clone();
            for _ in 0..40 {
                if mgr.get_job(&acc.job_id).unwrap().status == "succeeded" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(mgr.get_job(&acc.job_id).unwrap().status, "succeeded");
        }
        let listed = mgr.list();
        assert_eq!(listed.checkpoints.len(), 2);
        assert_eq!(listed.checkpoints[0].label, "step-2");
        assert_eq!(listed.checkpoints[1].label, "step-3");

        // Stale generation -> 409 Conflict
        let stale = mgr
            .start_restore(&last_id, &last_id, 999, true)
            .await
            .unwrap_err();
        assert_eq!(stale.status(), 409);

        // Missing allow_irreversible -> 400
        let no_irrev = mgr
            .start_restore(&last_id, &last_id, 1, false)
            .await
            .unwrap_err();
        assert_eq!(no_irrev.status(), 400);

        // Valid restore -> bumps vm_generation 1 -> 2 and reports clock_sync="unverified"
        let r_acc = mgr
            .start_restore(&last_id, &last_id, 1, true)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&r_acc.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let r_job = mgr.get_job(&r_acc.job_id).unwrap();
        assert_eq!(r_job.status, "succeeded");
        assert_eq!(r_job.vm_generation, 2);
        assert_eq!(r_job.clock_sync.as_deref(), Some("unverified"));

        // Delete requires BOTH allow_irreversible=true AND confirm_checkpoint_id == id (T2-05).
        assert_eq!(
            mgr.start_delete(&last_id, None, None)
                .await
                .unwrap_err()
                .status(),
            400
        );
        assert_eq!(
            mgr.start_delete(&last_id, Some(&last_id), None)
                .await
                .unwrap_err()
                .status(),
            400
        );
        assert_eq!(
            mgr.start_delete(&last_id, None, Some(true))
                .await
                .unwrap_err()
                .status(),
            400
        );

        // Pinned checkpoints cannot be deleted until unpinned (T2-05).
        mgr.update_checkpoint(&last_id, None, Some(true)).unwrap();
        assert_eq!(
            mgr.start_delete(&last_id, Some(&last_id), Some(true))
                .await
                .unwrap_err()
                .status(),
            409
        );
        mgr.update_checkpoint(&last_id, None, Some(false)).unwrap();

        // Delete remaining checkpoint
        let d_acc = mgr
            .start_delete(&last_id, Some(&last_id), Some(true))
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&d_acc.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(mgr.list().checkpoints.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_detects_peripheral_anon_blockers_and_restore_revokes_serial_lease() {
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let mut reader = BufReader::new(server_sock);
            let _ = reader
                .get_mut()
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = val.get("id").cloned().unwrap_or(Value::Null);
                let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                let ret = match exec {
                    "query-commands" => json!([
                        {"name": "snapshot-save"},
                        {"name": "snapshot-load"},
                        {"name": "snapshot-delete"}
                    ]),
                    "query-block" => json!([{
                        "device": "virtio0",
                        "inserted": {"ro": false, "drv": "qcow2", "node-name": "drive0"}
                    }]),
                    "qom-list" => {
                        let p = val
                            .get("arguments")
                            .and_then(|a| a.get("path"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if p == "/machine/peripheral-anon" {
                            json!([{"name": "device[0]", "type": "child<ivshmem-plain>"}])
                        } else {
                            json!([])
                        }
                    }
                    _ => json!({}),
                };
                let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                out.push(b'\n');
                if reader.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });

        let dir = temp_state_dir("anon");
        let serial = Arc::new(SerialConsoleManager::new(true));
        let lease = serial
            .acquire_or_renew_lease("agent-x", None, Some(30_000))
            .unwrap();
        let mgr = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            Some(Arc::clone(&serial)),
        ));
        mgr.set_qmp(Some(Arc::new(
            QmpClient::from_stream(client_sock).await.unwrap(),
        )))
        .await;
        let caps = mgr.discover_capabilities().await;
        assert!(!caps.full.available);
        assert!(caps.full.blockers.iter().any(|b| b == "ivshmem_attached"));

        // Switch to clean mock QMP, save + restore -> active serial lease must be revoked (T2-09).
        mgr.set_qmp(Some(spawn_mock_qmp(false).await)).await;
        let acc = mgr
            .start_create(Some("s1".to_string()), false)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&acc.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(serial.validate_lease(&lease.lease_id).is_ok());
        let r_acc = mgr
            .start_restore(&acc.checkpoint_id, &acc.checkpoint_id, 1, true)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&r_acc.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(serial.validate_lease(&lease.lease_id).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_detects_system_flash_pflash_raw_and_qcow2_vmstate_selection() {
        async fn spawn_pflash_qmp(pflash_drv: &'static str) -> Arc<QmpClient> {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            tokio::spawn(async move {
                let _ = server_sock
                    .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                    .await;
                let mut reader = BufReader::new(server_sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                    let ret = match exec {
                        "query-commands" => json!([
                            {"name": "snapshot-save"},
                            {"name": "snapshot-load"},
                            {"name": "snapshot-delete"}
                        ]),
                        "query-block" => json!([
                            {
                                "device": "",
                                "qdev": "/machine/system.flash0",
                                "inserted": {"ro": true, "drv": "raw", "node-name": "pf_code", "file": "/usr/share/OVMF/OVMF_CODE_4M.ms.fd"}
                            },
                            {
                                "device": "",
                                "qdev": "/machine/system.flash1",
                                "inserted": {"ro": false, "drv": pflash_drv, "node-name": "pf_vars", "file": "/srv/vm/efivars.img"}
                            },
                            {
                                "device": "",
                                "qdev": "/machine/peripheral-anon/device[0]/virtio-backend",
                                "inserted": {"ro": false, "drv": "qcow2", "node-name": "os_disk", "file": "/srv/vm/disk.qcow2"}
                            }
                        ]),
                        "qom-list" => json!([]),
                        _ => json!({}),
                    };
                    let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                    out.push(b'\n');
                    if reader.get_mut().write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
            Arc::new(QmpClient::from_stream(client_sock).await.unwrap())
        }

        let dir = temp_state_dir("pflash");
        let mgr = CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        );

        // Raw pflash1 configured via -blockdev (empty `device`, qdev `/machine/system.flash1`)
        // must report `writable_raw_pflash`, not `writable_raw_disk`.
        mgr.set_qmp(Some(spawn_pflash_qmp("raw").await)).await;
        let raw_caps = mgr.discover_capabilities().await;
        assert!(!raw_caps.full.available);
        assert!(
            raw_caps
                .full
                .blockers
                .iter()
                .any(|b| b == "writable_raw_pflash")
        );
        assert!(
            !raw_caps
                .full
                .blockers
                .iter()
                .any(|b| b == "writable_raw_disk")
        );

        // Converted qcow2 pflash1 listed before OS disk must be included in `devices`
        // for atomic NVRAM rollback, while selecting `os_disk` (not `pf_vars`) as `vmstate`.
        mgr.set_qmp(Some(spawn_pflash_qmp("qcow2").await)).await;
        let qcow2_caps = mgr.discover_capabilities().await;
        assert!(qcow2_caps.full.available);
        assert!(qcow2_caps.full.blockers.is_empty());
        assert_eq!(qcow2_caps.full.vmstate.as_deref(), Some("os_disk"));
        assert_eq!(qcow2_caps.full.devices, vec!["pf_vars", "os_disk"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_uses_basename_for_pflash_and_never_picks_pflash_as_vmstate() {
        async fn spawn_custom_blocks(blocks: Value) -> Arc<QmpClient> {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            tokio::spawn(async move {
                let _ = server_sock
                    .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                    .await;
                let mut reader = BufReader::new(server_sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                    let ret = match exec {
                        "query-commands" => json!([
                            {"name": "snapshot-save"},
                            {"name": "snapshot-load"},
                            {"name": "snapshot-delete"}
                        ]),
                        "query-block" => blocks.clone(),
                        "qom-list" => json!([]),
                        _ => json!({}),
                    };
                    let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                    out.push(b'\n');
                    if reader.get_mut().write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
            Arc::new(QmpClient::from_stream(client_sock).await.unwrap())
        }

        let dir = temp_state_dir("basename");
        let mgr = CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        );

        // T2-05: OS disk under a parent dir containing "nvram" must be classified as
        // `writable_raw_disk`, NOT `writable_raw_pflash`.
        mgr.set_qmp(Some(
            spawn_custom_blocks(json!([{
                "device": "virtio0",
                "qdev": "/machine/peripheral-anon/device[0]/virtio-backend",
                "inserted": {"ro": false, "drv": "raw", "node-name": "os_raw", "file": "/srv/nvram-lab/os.raw"}
            }]))
            .await,
        ))
        .await;
        let raw_os_caps = mgr.discover_capabilities().await;
        assert!(!raw_os_caps.full.available);
        assert!(
            raw_os_caps
                .full
                .blockers
                .iter()
                .any(|b| b == "writable_raw_disk")
        );
        assert!(
            !raw_os_caps
                .full
                .blockers
                .iter()
                .any(|b| b == "writable_raw_pflash")
        );

        // T2-06: Only a writable qcow2 pflash1 with no non-pflash OS disk must fail
        // with `no_qcow2_os_disk` and `vmstate == None` (never fall back to pflash1).
        mgr.set_qmp(Some(
            spawn_custom_blocks(json!([{
                "device": "pflash1",
                "qdev": "/machine/system.flash1",
                "inserted": {"ro": false, "drv": "qcow2", "node-name": "pf_vars", "file": "/srv/vm/vars.qcow2"}
            }]))
            .await,
        ))
        .await;
        let pflash_only = mgr.discover_capabilities().await;
        assert!(!pflash_only.full.available);
        assert!(pflash_only.full.vmstate.is_none());
        assert!(
            pflash_only
                .full
                .blockers
                .iter()
                .any(|b| b == "no_qcow2_os_disk")
        );

        // T3-01: hv-passthrough error includes actionable Hyper-V flag hint.
        let enriched =
            enrich_snapshot_save_error("'hv-passthrough' CPU flag prevents migration".to_string());
        assert!(enriched.contains("hv_relaxed,hv_vapic,hv_spinlocks=0x1fff"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_proactively_detects_hv_passthrough_and_fails_open_otherwise() {
        #[derive(Clone, Copy)]
        enum HvMode {
            True,
            False,
            PropertyNotFound,
        }

        async fn spawn_hv_qmp(mode: HvMode) -> Arc<QmpClient> {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            tokio::spawn(async move {
                let _ = server_sock
                    .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                    .await;
                let mut reader = BufReader::new(server_sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                    let reply = match exec {
                        "query-commands" => json!({
                            "return": [
                                {"name": "snapshot-save"},
                                {"name": "snapshot-load"},
                                {"name": "snapshot-delete"}
                            ],
                            "id": id
                        }),
                        "query-block" => json!({
                            "return": [{
                                "device": "virtio0",
                                "inserted": {"ro": false, "drv": "qcow2", "node-name": "drive0"}
                            }],
                            "id": id
                        }),
                        "qom-list" => json!({"return": [], "id": id}),
                        "query-cpus-fast" => json!({
                            "return": [{"cpu-index": 0, "qom-path": "/machine/unattached/device[0]"}],
                            "id": id
                        }),
                        "qom-get" => match mode {
                            HvMode::True => json!({"return": true, "id": id}),
                            HvMode::False => json!({"return": false, "id": id}),
                            HvMode::PropertyNotFound => json!({
                                "error": {
                                    "class": "PropertyNotFound",
                                    "desc": "Property 'host-x86_64-cpu.hv-passthrough' not found"
                                },
                                "id": id
                            }),
                        },
                        _ => json!({"return": {}, "id": id}),
                    };
                    let mut out = serde_json::to_vec(&reply).unwrap();
                    out.push(b'\n');
                    if reader.get_mut().write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
            Arc::new(QmpClient::from_stream(client_sock).await.unwrap())
        }

        let dir = temp_state_dir("hv-preflight");
        let mgr = CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        );

        // 1. hv-passthrough == true -> blocked proactively with actionable message.
        mgr.set_qmp(Some(spawn_hv_qmp(HvMode::True).await)).await;
        let blocked = mgr.discover_capabilities().await;
        assert!(!blocked.full.available);
        assert!(
            blocked
                .full
                .blockers
                .iter()
                .any(|b| b.starts_with("hv_passthrough_cpu")
                    && b.contains("hv_relaxed,hv_vapic,hv_spinlocks=0x1fff")),
            "expected hv_passthrough_cpu blocker, got {:?}",
            blocked.full.blockers
        );

        // 2. hv-passthrough == false -> available.
        mgr.set_qmp(Some(spawn_hv_qmp(HvMode::False).await)).await;
        let ok_false = mgr.discover_capabilities().await;
        assert!(ok_false.full.available);
        assert!(ok_false.full.blockers.is_empty());

        // 3. PropertyNotFound (non-Hyper-V / macOS / Linux VM) -> fail-open, available.
        mgr.set_qmp(Some(spawn_hv_qmp(HvMode::PropertyNotFound).await))
            .await;
        let ok_missing = mgr.discover_capabilities().await;
        assert!(ok_missing.full.available);
        assert!(ok_missing.full.blockers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restore_syncs_guest_clock_via_qga_and_warns_non_fatally_on_failure() {
        use tokio::net::UnixListener;

        let dir = temp_state_dir("qga-restore");
        let qga_ok_sock = dir.join("qga-ok.sock");
        let listener = UnixListener::bind(&qga_ok_sock).unwrap();
        let qga_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut sync_line = Vec::new();
            let _ = reader.read_until(b'\n', &mut sync_line).await.unwrap();
            let json_start = sync_line.iter().position(|&b| b == b'{').unwrap();
            let req: Value = serde_json::from_slice(&sync_line[json_start..]).unwrap();
            let id = req["arguments"]["id"].as_i64().unwrap();
            let mut reply = vec![0xFFu8];
            reply.extend_from_slice(format!("{{\"return\":{id}}}\n").as_bytes());
            reader.get_mut().write_all(&reply).await.unwrap();

            let mut set_line = String::new();
            reader.read_line(&mut set_line).await.unwrap();
            let set_req: Value = serde_json::from_str(&set_line).unwrap();
            assert_eq!(set_req["execute"], "guest-set-time");
            assert!(set_req["arguments"]["time"].as_i64().unwrap() > 0);
            reader
                .get_mut()
                .write_all(b"{\"return\":{}}\n")
                .await
                .unwrap();
        });

        let mgr_ok = Arc::new(
            CheckpointManager::new(
                CheckpointConfig {
                    enabled: true,
                    state_dir: dir.clone(),
                    max_unpinned: 3,
                    max_pinned: 5,
                    min_free_bytes: 0,
                    auto_prune: true,
                },
                None,
                None,
            )
            .with_qga_socket(Some(qga_ok_sock.clone())),
        );
        mgr_ok.set_qmp(Some(spawn_mock_qmp(false).await)).await;

        let save = mgr_ok
            .start_create(Some("before-qga".into()), false)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr_ok.get_job(&save.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let restore = mgr_ok
            .start_restore(&save.checkpoint_id, &save.checkpoint_id, 1, true)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr_ok.get_job(&restore.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let job = mgr_ok.get_job(&restore.job_id).unwrap();
        assert_eq!(job.status, "succeeded");
        assert_eq!(job.clock_sync.as_deref(), Some("synced"));
        assert!(job.warning.is_none());
        assert!(job.error.is_none());
        qga_server.await.unwrap();

        // Missing QGA socket must NOT fail the restore — reports clock_sync="qga_failed" + warning.
        let mgr_fail = Arc::new(
            CheckpointManager::new(
                CheckpointConfig {
                    enabled: true,
                    state_dir: dir.clone(),
                    max_unpinned: 3,
                    max_pinned: 5,
                    min_free_bytes: 0,
                    auto_prune: true,
                },
                None,
                None,
            )
            .with_qga_socket(Some(dir.join("missing-qga.sock"))),
        );
        mgr_fail.set_qmp(Some(spawn_mock_qmp(false).await)).await;
        let cur_gen = mgr_fail.vm_generation();
        let restore2 = mgr_fail
            .start_restore(&save.checkpoint_id, &save.checkpoint_id, cur_gen, true)
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr_fail.get_job(&restore2.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let job2 = mgr_fail.get_job(&restore2.job_id).unwrap();
        assert_eq!(job2.status, "succeeded");
        assert_eq!(job2.clock_sync.as_deref(), Some("qga_failed"));
        assert!(job2.error.is_none());
        assert!(
            job2.warning
                .as_deref()
                .is_some_and(|w| w.contains("post-restore QGA clock sync failed"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn capabilities_blocks_non_migratable_virtio_sound_gpu_gl_and_migrate_reasons() {
        async fn spawn_device_qmp(
            periph: Value,
            periph_anon: Value,
            unattached: Value,
            migrate: Value,
        ) -> Arc<QmpClient> {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            tokio::spawn(async move {
                let _ = server_sock
                    .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                    .await;
                let mut reader = BufReader::new(server_sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                    let ret = match exec {
                        "query-commands" => json!([
                            {"name": "snapshot-save"},
                            {"name": "snapshot-load"},
                            {"name": "snapshot-delete"}
                        ]),
                        "query-block" => json!([{
                            "device": "virtio0",
                            "inserted": {"ro": false, "drv": "qcow2", "node-name": "drive0"}
                        }]),
                        "qom-list" => {
                            let p = val
                                .get("arguments")
                                .and_then(|a| a.get("path"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            match p {
                                "/machine/peripheral" => periph.clone(),
                                "/machine/peripheral-anon" => periph_anon.clone(),
                                "/machine/unattached" => unattached.clone(),
                                _ => json!([]),
                            }
                        }
                        "query-migrate" => migrate.clone(),
                        _ => json!({}),
                    };
                    let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                    out.push(b'\n');
                    if reader.get_mut().write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
            Arc::new(QmpClient::from_stream(client_sock).await.unwrap())
        }

        let dir = temp_state_dir("non-migratable");
        let mgr = CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        );

        // 1. Anonymous virtio-sound-pci must flip full.available -> false with actionable blocker.
        mgr.set_qmp(Some(
            spawn_device_qmp(
                json!([]),
                json!([{"name": "device[4]", "type": "child<virtio-sound-pci>"}]),
                json!([]),
                json!({"status": "none"}),
            )
            .await,
        ))
        .await;
        let caps_snd_pci = mgr.discover_capabilities().await;
        assert!(!caps_snd_pci.full.available);
        assert!(
            caps_snd_pci
                .full
                .blockers
                .iter()
                .any(|b| b.starts_with("virtio_sound_attached")),
            "expected virtio_sound_attached blocker, got {:?}",
            caps_snd_pci.full.blockers
        );

        // 2. Named virtio-sound-device (virtio-mmio) must also be blocked.
        mgr.set_qmp(Some(
            spawn_device_qmp(
                json!([{"name": "snd0", "type": "child<virtio-sound-device>"}]),
                json!([]),
                json!([]),
                json!({"status": "none"}),
            )
            .await,
        ))
        .await;
        let caps_snd_dev = mgr.discover_capabilities().await;
        assert!(!caps_snd_dev.full.available);
        assert!(
            caps_snd_dev
                .full
                .blockers
                .iter()
                .any(|b| b.starts_with("virtio_sound_attached"))
        );

        // 3. Non-migratable 3D/GL GPU devices (virtio-gpu-gl-pci / virtio-vga-gl) must be blocked.
        mgr.set_qmp(Some(
            spawn_device_qmp(
                json!([]),
                json!([{"name": "device[2]", "type": "child<virtio-gpu-gl-pci>"}]),
                json!([]),
                json!({"status": "none"}),
            )
            .await,
        ))
        .await;
        let caps_gl = mgr.discover_capabilities().await;
        assert!(!caps_gl.full.available);
        assert!(
            caps_gl
                .full
                .blockers
                .iter()
                .any(|b| b.starts_with("virtio_gpu_gl_attached")),
            "expected virtio_gpu_gl_attached blocker, got {:?}",
            caps_gl.full.blockers
        );

        // 4. QEMU query-migrate blocked-reasons must surface unknown runtime blockers too.
        mgr.set_qmp(Some(
            spawn_device_qmp(
                json!([]),
                json!([]),
                json!([]),
                json!({
                    "status": "none",
                    "blocked-reasons": ["State blocked by non-migratable device 'custom-dev'"]
                }),
            )
            .await,
        ))
        .await;
        let caps_mig = mgr.discover_capabilities().await;
        assert!(!caps_mig.full.available);
        assert!(
            caps_mig
                .full
                .blockers
                .iter()
                .any(|b| b.starts_with("migration_blocked:") && b.contains("custom-dev")),
            "expected migration_blocked entry, got {:?}",
            caps_mig.full.blockers
        );

        // 5. Migratable audio & 2D GPU devices (ich9-intel-hda, usb-audio, virtio-gpu-pci, virtio-vga)
        //    must NOT trigger false positives.
        mgr.set_qmp(Some(
            spawn_device_qmp(
                json!([
                    {"name": "gpu0", "type": "child<virtio-gpu-pci>"},
                    {"name": "audio0", "type": "child<usb-audio>"}
                ]),
                json!([
                    {"name": "device[0]", "type": "child<ich9-intel-hda>"},
                    {"name": "device[1]", "type": "child<virtio-vga>"}
                ]),
                json!([{"name": "device[0]", "type": "child<cortex-a57-arm-cpu>"}]),
                json!({"status": "none"}),
            )
            .await,
        ))
        .await;
        let caps_ok = mgr.discover_capabilities().await;
        assert!(
            caps_ok.full.available,
            "migratable devices falsely blocked: {:?}",
            caps_ok.full.blockers
        );
        assert!(caps_ok.full.blockers.is_empty());

        let enriched = enrich_snapshot_save_error(
            "State blocked by non-migratable device '0000:00:04.0/virtio-sound-device'".to_string(),
        );
        assert!(enriched.contains("ich9-intel-hda"));
        assert!(enriched.contains("usb-audio"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disk_only_stays_available_and_creates_when_gpu_gl_and_usb_audio_block_full() {
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let saved_tags = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let deleted_tags = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let saved_srv = Arc::clone(&saved_tags);
        let deleted_srv = Arc::clone(&deleted_tags);

        tokio::spawn(async move {
            let _ = server_sock
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await;
            let mut reader = BufReader::new(server_sock);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = val.get("id").cloned().unwrap_or(Value::Null);
                let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                let ret = match exec {
                    "query-commands" => json!([
                        {"name": "snapshot-save"},
                        {"name": "snapshot-load"},
                        {"name": "snapshot-delete"},
                        {"name": "blockdev-snapshot-internal-sync"},
                        {"name": "blockdev-snapshot-delete-internal-sync"},
                        {"name": "transaction"}
                    ]),
                    "query-block" => json!([{
                        "device": "",
                        "qdev": "/machine/peripheral-anon/device[0]/virtio-backend",
                        "inserted": {"ro": false, "drv": "qcow2", "node-name": "os_disk"}
                    }]),
                    "qom-list" => {
                        let p = val
                            .get("arguments")
                            .and_then(|a| a.get("path"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if p == "/machine/peripheral-anon" {
                            json!([{"name": "device[2]", "type": "child<virtio-gpu-gl-pci>"}])
                        } else {
                            json!([])
                        }
                    }
                    "query-migrate" => json!({
                        "status": "none",
                        "blocked-reasons": [
                            "virgl is not yet migratable",
                            "non-migratable device: 0000:00:03.0/3/usb-audio"
                        ]
                    }),
                    "blockdev-snapshot-internal-sync" => {
                        let dev = val["arguments"]["device"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let name = val["arguments"]["name"].as_str().unwrap_or("").to_string();
                        saved_srv.lock().unwrap().push((dev, name));
                        json!({})
                    }
                    "blockdev-snapshot-delete-internal-sync" => {
                        let dev = val["arguments"]["device"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        let name = val["arguments"]["name"].as_str().unwrap_or("").to_string();
                        deleted_srv.lock().unwrap().push((dev, name.clone()));
                        json!({"id": "1", "name": name})
                    }
                    _ => json!({}),
                };
                let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                out.push(b'\n');
                if reader.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });

        // Verify CheckpointMode parsing accepts both `mode` and `disk_only` and rejects conflicts.
        assert_eq!(
            CheckpointMode::from_request(None, None).unwrap(),
            CheckpointMode::Full
        );
        assert_eq!(
            CheckpointMode::from_request(Some("disk_only"), None).unwrap(),
            CheckpointMode::DiskOnly
        );
        assert_eq!(
            CheckpointMode::from_request(None, Some(true)).unwrap(),
            CheckpointMode::DiskOnly
        );
        assert_eq!(
            CheckpointMode::from_request(Some("disk_only"), Some(true)).unwrap(),
            CheckpointMode::DiskOnly
        );
        assert_eq!(
            CheckpointMode::from_request(Some("full"), Some(true))
                .unwrap_err()
                .status(),
            400
        );
        assert_eq!(
            CheckpointMode::from_request(Some("bogus"), None)
                .unwrap_err()
                .status(),
            400
        );

        let dir = temp_state_dir("disk-only");
        let mgr = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        ));
        mgr.set_qmp(Some(Arc::new(
            QmpClient::from_stream(client_sock).await.unwrap(),
        )))
        .await;

        let caps = mgr.discover_capabilities().await;
        assert!(!caps.full.available);
        assert!(
            caps.full
                .blockers
                .iter()
                .any(|b| b.starts_with("virtio_gpu_gl_attached"))
        );
        assert!(caps.full.blockers.iter().any(|b| b.contains("usb-audio")));
        assert!(
            caps.disk_only.available,
            "disk_only must remain available despite GPU GL / usb-audio blockers: {:?}",
            caps.disk_only.blockers
        );
        assert!(caps.disk_only.requires_reboot);
        assert!(caps.disk_only.blockers.is_empty());
        assert_eq!(caps.disk_only.devices, vec!["os_disk".to_string()]);

        // Full create is rejected with 409 Conflict.
        assert_eq!(
            mgr.start_create(Some("full-blocked".into()), false)
                .await
                .unwrap_err()
                .status(),
            409
        );

        // Disk-only create succeeds cleanly without checking RAM migration blockers.
        let acc = mgr
            .start_create_with_mode(
                Some("venus-disk-snap".into()),
                false,
                CheckpointMode::DiskOnly,
            )
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&acc.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(mgr.get_job(&acc.job_id).unwrap().status, "succeeded");
        let list = mgr.list();
        assert_eq!(list.checkpoints.len(), 1);
        assert_eq!(list.checkpoints[0].mode, CheckpointMode::DiskOnly);
        assert!(list.checkpoints[0].vmstate.is_empty());
        assert_eq!(saved_tags.lock().unwrap().len(), 1);
        assert_eq!(saved_tags.lock().unwrap()[0].0, "os_disk");

        // Live restore of disk-only checkpoint fails closed with 409 Conflict (requires reboot).
        let restore_err = mgr
            .start_restore(&acc.checkpoint_id, &acc.checkpoint_id, 1, true)
            .await
            .unwrap_err();
        assert_eq!(restore_err.status(), 409);

        // Delete removes disk-only snapshot via blockdev-snapshot-delete-internal-sync.
        let del = mgr
            .start_delete(&acc.checkpoint_id, Some(&acc.checkpoint_id), Some(true))
            .await
            .unwrap();
        for _ in 0..40 {
            if mgr.get_job(&del.job_id).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(mgr.get_job(&del.job_id).unwrap().status, "succeeded");
        assert!(mgr.list().checkpoints.is_empty());
        assert_eq!(deleted_tags.lock().unwrap().len(), 1);
        assert_eq!(deleted_tags.lock().unwrap()[0].0, "os_disk");

        let _ = fs::remove_dir_all(&dir);
    }
}
