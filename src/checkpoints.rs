//! Opt-in Tier 1 QEMU Agent Checkpoints / "Time Machine" (`CHECKPOINTS_ENABLED`).
//!
//! Uses `selkies-qemu`'s existing live [`QmpClient`] connection — NO arbitrary
//! QMP passthrough, NO guest agent required:
//! - Live compatibility discovery (`query-status`, `query-commands`,
//!   `query-block`, `query-named-block-nodes`, `query-jobs`) surfacing exact
//!   actionable blockers (`writable_raw_disk`, `writable_raw_pflash`,
//!   `ivshmem_attached`, `virtiofs_attached`, `vfio_attached`, `qmp_unavailable`).
//! - Async QMP `snapshot-save` / `snapshot-load` / `snapshot-delete` with
//!   server-generated tags (`sq_<id>`), `150 ms` `query-jobs` polling,
//!   `job-dismiss`, and durable `checkpoints.json` manifest.
//! - Per-VM operation gate (`423 Locked`), `vm_generation` monotonic counter
//!   (`409 Conflict` on stale restore), irreversible-action confirmation gate,
//!   HID key release before save, serial bootstrap reset on restore, and
//!   bounded unpinned auto-pruning.

use std::collections::HashMap;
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
use crate::qmp::QmpClient;
use crate::types::InputEvent;

const JOB_POLL_INTERVAL: Duration = Duration::from_millis(150);
const JOB_MAX_WAIT: Duration = Duration::from_secs(300);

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: String,
    pub tag: String,
    pub label: String,
    pub pinned: bool,
    pub created_ms: u64,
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
    active_job: Option<String>,
}

pub struct CheckpointManager {
    cfg: CheckpointConfig,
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
            qmp: RwLock::new(None),
            input_tx,
            serial,
            vm_generation: AtomicU64::new(vm_gen),
            state: Mutex::new(CheckpointState {
                checkpoints: persisted.checkpoints,
                jobs: HashMap::new(),
                active_job: None,
            }),
        }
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

    fn free_bytes(&self) -> u64 {
        available_disk_bytes(&self.cfg.state_dir).unwrap_or(0)
    }

    /// Queries QEMU live via QMP to discover writable `qcow2` nodes and any
    /// device/format blockers preventing Tier 1 `snapshot-save`.
    pub async fn discover_capabilities(&self) -> CheckpointCapabilities {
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
            return CheckpointCapabilities {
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
                },
                active_job,
                vm_generation,
                free_bytes,
            };
        };

        let mut blockers = Vec::new();
        let mut devices = Vec::new();
        let mut vmstate: Option<String> = None;

        // 1. Check snapshot-* QMP commands exist.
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

        // 2. Inspect writable guest-visible block nodes via `query-block` + `query-named-block-nodes`.
        let named = qmp
            .cmd("query-named-block-nodes", None)
            .await
            .unwrap_or(Value::Null);
        let blocks = qmp.cmd("query-block", None).await.unwrap_or(Value::Null);

        let mut attached_nodes: HashMap<String, (String, bool, bool)> = HashMap::new();
        if let Some(arr) = named.as_array() {
            for node in arr {
                let Some(node_name) = node.get("node-name").and_then(Value::as_str) else {
                    continue;
                };
                let drv = node
                    .get("drv")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let ro = node.get("ro").and_then(Value::as_bool).unwrap_or(false);
                let is_backing = node
                    .get("image")
                    .and_then(|i| i.get("backing-filename"))
                    .is_some();
                attached_nodes.insert(node_name.to_string(), (drv, ro, is_backing));
            }
        }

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
                let is_pflash = dev_name.contains("pflash")
                    || qdev.contains("pflash")
                    || dev_name.contains("vars")
                    || inserted
                        .get("file")
                        .and_then(Value::as_str)
                        .is_some_and(|f| f.ends_with(".vars") || f.contains("OVMF_VARS"));

                if drv == "qcow2" && !node_name.is_empty() {
                    if !devices.iter().any(|d| d == node_name) {
                        devices.push(node_name.to_string());
                    }
                    if vmstate.is_none() && !is_pflash {
                        vmstate = Some(node_name.to_string());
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
        if vmstate.is_none() {
            vmstate = devices.first().cloned();
        }
        if devices.is_empty() && !blockers.iter().any(|b| b == "writable_raw_disk") {
            blockers.push("no_writable_qcow2_disk".to_string());
        }

        // 3. Check QOM peripheral tree for known migration/snapshot blockers.
        let mut qom_args = Map::new();
        qom_args.insert(
            "path".to_string(),
            Value::String("/machine/peripheral".to_string()),
        );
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
            }
        }

        let available = blockers.is_empty() && vmstate.is_some() && !devices.is_empty();
        CheckpointCapabilities {
            enabled: self.cfg.enabled,
            full: FullCheckpointCaps {
                available,
                blockers,
                vmstate,
                devices,
            },
            disk_only: DiskOnlyCaps {
                available: false,
                requires_reboot: true,
            },
            active_job,
            vm_generation,
            free_bytes,
        }
    }

    pub fn list(&self) -> CheckpointListResponse {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        CheckpointListResponse {
            vm_generation: self.vm_generation(),
            free_bytes: self.free_bytes(),
            max_unpinned: self.cfg.max_unpinned,
            max_pinned: self.cfg.max_pinned,
            checkpoints: guard.checkpoints.clone(),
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

    /// Starts an asynchronous QMP `snapshot-save` job (`202 Accepted`).
    pub async fn start_create(
        self: &Arc<Self>,
        label: Option<String>,
        pinned: bool,
    ) -> Result<CheckpointJobAccepted, CheckpointError> {
        let caps = self.discover_capabilities().await;
        if !caps.full.available {
            return Err(CheckpointError::Conflict(format!(
                "live full checkpoint unavailable: {}",
                caps.full.blockers.join(", ")
            )));
        }
        let free = self.free_bytes();
        if self.cfg.min_free_bytes > 0 && free > 0 && free < self.cfg.min_free_bytes {
            return Err(CheckpointError::InsufficientStorage(format!(
                "insufficient free space ({free} B < {} B)",
                self.cfg.min_free_bytes
            )));
        }
        let qmp = self
            .qmp
            .read()
            .await
            .clone()
            .ok_or_else(|| CheckpointError::Unavailable("QMP is not connected".to_string()))?;

        let (vmstate, devices) = (
            caps.full
                .vmstate
                .ok_or_else(|| CheckpointError::Conflict("no vmstate node".to_string()))?,
            caps.full.devices,
        );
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
            guard.jobs.insert(
                job_id.clone(),
                CheckpointJobView {
                    job_id: job_id.clone(),
                    kind: "save".to_string(),
                    checkpoint_id: checkpoint_id.clone(),
                    status: "running".to_string(),
                    error: None,
                    clock_sync: None,
                    vm_generation: self.vm_generation(),
                },
            );
        }

        let mgr = Arc::clone(self);
        let jid = job_id.clone();
        let cid = checkpoint_id.clone();
        tokio::spawn(async move {
            // Release any held HID keys/buttons before capturing VM state.
            if let Some(tx) = mgr.input_tx.as_ref() {
                let _ = tx.send(InputEvent::ReleaseAll).await;
            }
            let mut args = Map::new();
            args.insert("job-id".into(), Value::String(jid.clone()));
            args.insert("tag".into(), Value::String(tag.clone()));
            args.insert("vmstate".into(), Value::String(vmstate.clone()));
            args.insert(
                "devices".into(),
                Value::Array(devices.iter().cloned().map(Value::String).collect()),
            );

            let outcome = run_qmp_job(&qmp, "snapshot-save", args, &jid).await;
            let mut prune_tags: Vec<(String, String)> = Vec::new();
            {
                let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
                match outcome {
                    Ok(()) => {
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
                            vmstate: vmstate.clone(),
                            devices: devices.clone(),
                            vm_generation: mgr.vm_generation(),
                        });
                        if mgr.cfg.auto_prune {
                            while guard.checkpoints.iter().filter(|c| !c.pinned).count()
                                > mgr.cfg.max_unpinned
                            {
                                if let Some(pos) = guard.checkpoints.iter().position(|c| !c.pinned)
                                {
                                    let old = guard.checkpoints.remove(pos);
                                    prune_tags.push((old.id, old.tag));
                                } else {
                                    break;
                                }
                            }
                        }
                        mgr.persist_locked(&guard.checkpoints);
                        if let Some(job) = guard.jobs.get_mut(&jid) {
                            job.status = "succeeded".to_string();
                        }
                        info!(target: "checkpoints", checkpoint_id = %cid, "saved VM checkpoint");
                    }
                    Err((status, err)) => {
                        if let Some(job) = guard.jobs.get_mut(&jid) {
                            job.status = status;
                            job.error = Some(err);
                        }
                    }
                }
                guard.active_job = None;
            }

            // Best-effort auto-prune deletion of displaced oldest unpinned snapshots.
            for (old_id, old_tag) in prune_tags {
                let del_jid = format!("job_prune_{old_id}");
                let mut dargs = Map::new();
                dargs.insert("job-id".into(), Value::String(del_jid.clone()));
                dargs.insert("tag".into(), Value::String(old_tag));
                dargs.insert(
                    "devices".into(),
                    Value::Array(devices.iter().cloned().map(Value::String).collect()),
                );
                let _ = run_qmp_job(&qmp, "snapshot-delete", dargs, &del_jid).await;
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
            guard.active_job = Some(job_id.clone());
            guard.jobs.insert(
                job_id.clone(),
                CheckpointJobView {
                    job_id: job_id.clone(),
                    kind: "restore".to_string(),
                    checkpoint_id: rec.id.clone(),
                    status: "running".to_string(),
                    error: None,
                    clock_sync: None,
                    vm_generation: cur_gen,
                },
            );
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
            let mut guard = mgr.state.lock().unwrap_or_else(|e| e.into_inner());
            match outcome {
                Ok(()) => {
                    let new_gen = mgr.vm_generation.fetch_add(1, Ordering::AcqRel) + 1;
                    if let Some(serial) = mgr.serial.as_ref() {
                        serial.set_bootstrapped_powershell(false);
                    }
                    mgr.persist_locked(&guard.checkpoints);
                    if let Some(job) = guard.jobs.get_mut(&jid) {
                        job.status = "succeeded".to_string();
                        job.vm_generation = new_gen;
                        job.clock_sync = Some("unverified".to_string());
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
        if let Some(false) = allow_irreversible {
            return Err(CheckpointError::BadRequest(
                "delete requires allow_irreversible=true".to_string(),
            ));
        }
        if let Some(confirm) = confirm_checkpoint_id
            && confirm != id
        {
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
            guard.active_job = Some(job_id.clone());
            guard.jobs.insert(
                job_id.clone(),
                CheckpointJobView {
                    job_id: job_id.clone(),
                    kind: "delete".to_string(),
                    checkpoint_id: rec.id.clone(),
                    status: "running".to_string(),
                    error: None,
                    clock_sync: None,
                    vm_generation: self.vm_generation(),
                },
            );
            rec
        };

        let mgr = Arc::clone(self);
        let jid = job_id.clone();
        let cid = rec.id.clone();
        tokio::spawn(async move {
            let mut args = Map::new();
            args.insert("job-id".into(), Value::String(jid.clone()));
            args.insert("tag".into(), Value::String(rec.tag.clone()));
            args.insert(
                "devices".into(),
                Value::Array(rec.devices.iter().cloned().map(Value::String).collect()),
            );

            let outcome = run_qmp_job(&qmp, "snapshot-delete", args, &jid).await;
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

/// Runs a QMP snapshot job (`snapshot-save`/`snapshot-load`/`snapshot-delete`),
/// polls `query-jobs` every 150 ms until `concluded`, and calls `job-dismiss`.
async fn run_qmp_job(
    qmp: &QmpClient,
    cmd: &str,
    args: Map<String, Value>,
    job_id: &str,
) -> Result<(), (String, String)> {
    if let Err(err) = qmp.cmd(cmd, Some(args)).await {
        return Err(("failed".to_string(), err));
    }

    let deadline = tokio::time::Instant::now() + JOB_MAX_WAIT;
    loop {
        tokio::time::sleep(JOB_POLL_INTERVAL).await;
        if tokio::time::Instant::now() >= deadline {
            return Err((
                "outcome_unknown".to_string(),
                format!("timed out waiting for QMP job {job_id}"),
            ));
        }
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
            // Job already vanished (already dismissed or completed).
            return Ok(());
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
}
