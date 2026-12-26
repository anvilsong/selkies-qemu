// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![forbid(unsafe_code)]

//! Bounded conditional micro-plan executor for the `:9090` automation API.
//!
//! Executes declarative multi-step UI plans locally with strict resource bounds,
//! zero shell execution, idempotency deduplication, `irreversible` timeout
//! safety (`outcome_unknown`), and a `RUNNING -> NEEDS_DECISION -> RESUME`
//! pause/resume state machine backed by single-use CSPRNG tokens and atomic
//! `state_hash` revalidation.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Heap-allocated `Send` future alias used by [`AutomationHost`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Maximum number of declarative steps allowed in a single plan request.
pub const MAX_PLAN_STEPS: usize = 64;
/// Maximum wall-clock execution deadline allowed for a single plan (60 s).
pub const MAX_PLAN_DEADLINE_MS: u64 = 60_000;
/// Default execution deadline when omitted from a plan request (15 s).
pub const DEFAULT_PLAN_DEADLINE_MS: u64 = 15_000;
/// Maximum number of concurrently paused (`NEEDS_DECISION`) plans retained in memory.
pub const MAX_ACTIVE_PAUSED_PLANS: usize = 32;
/// Time-to-live for paused plan checkpoints before automatic expiration.
pub const PAUSED_PLAN_TTL: Duration = Duration::from_secs(30);
/// Maximum number of cached idempotency responses retained in memory.
pub const MAX_IDEMPOTENCY_ENTRIES: usize = 128;
/// Time-to-live for cached idempotency responses.
pub const IDEMPOTENCY_TTL: Duration = Duration::from_secs(300);
/// Maximum total step transitions per plan (prevents infinite loops via jumps).
pub const MAX_EXECUTED_ITERATIONS: usize = 128;
/// Maximum decoded upload size accepted by the `upload` plan step (16 MiB).
pub const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum text length accepted by `type_into` / `clipboard_set` steps.
pub const MAX_STEP_TEXT_BYTES: usize = 64 * 1024;
/// Maximum serialized byte size retained per step `detail` payload (P0-7).
pub const MAX_STEP_DETAIL_BYTES: usize = 16 * 1024;
/// Maximum aggregate serialized byte budget across all cached idempotency responses (P0-7).
pub const MAX_IDEMPOTENCY_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Bounded timeout for `release_all` cleanup on pause, abort, or timeout (P1-4).
const RELEASE_ALL_TIMEOUT: Duration = Duration::from_millis(500);

// ---- Host contract types -----------------------------------------------------------------------

/// Error returned by [`AutomationHost`] implementations.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub timed_out: bool,
}

impl HostError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            timed_out: false,
        }
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            code: "timeout".to_string(),
            message: message.into(),
            timed_out: true,
        }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HostError {}

/// Normalized UI element returned by [`AutomationHost::ui_tree`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostUiElement {
    pub id: String,
    pub role: String,
    pub text: String,
    /// Bounding box `[x, y, width, height]` in guest display pixels.
    #[serde(rename = "box")]
    pub box_rect: [i32; 4],
    #[serde(default)]
    pub flags: u32,
    #[serde(default)]
    pub known_flags: u32,
    #[serde(default)]
    pub ocr_conf: Option<u16>,
    #[serde(default)]
    pub vis_conf: Option<u16>,
    #[serde(default)]
    pub track_conf: Option<u16>,
    #[serde(default)]
    pub parent: Option<String>,
}

impl HostUiElement {
    /// Center point `[cx, cy]` of the element bounding box.
    pub fn center(&self) -> [i32; 2] {
        let [x, y, w, h] = self.box_rect;
        [x.saturating_add(w / 2), y.saturating_add(h / 2)]
    }

    /// Best available calibrated confidence in `[0..1000]` without multiplying
    /// independent probability signals.
    pub fn effective_text_confidence(&self) -> Option<u16> {
        self.ocr_conf.or(self.vis_conf)
    }
}

/// Snapshot of UI perception state returned by [`AutomationHost::ui_tree`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostUiTree {
    pub epoch: String,
    pub rev: u64,
    pub screen_hash: String,
    pub state_hash: String,
    pub elements: Vec<HostUiElement>,
    /// Compact `ui.1` diff or full representation suitable for `NEEDS_DECISION` / `STATE_CHANGED`.
    pub diff: Value,
}

/// Template match bounding box and score (`[0..1000]`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostTemplateMatch {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub score_milli: u16,
}

impl HostTemplateMatch {
    pub fn center(&self) -> [i32; 2] {
        [
            self.x.saturating_add(self.w / 2),
            self.y.saturating_add(self.h / 2),
        ]
    }
}

/// Result of [`AutomationHost::wait_change`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostWaitChange {
    pub changed: bool,
    pub frame_seq: u64,
    pub changed_pixels: u32,
    pub elapsed_ms: u64,
}

/// Result of [`AutomationHost::wait_stable`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct HostWaitStable {
    pub stable: bool,
    pub frame_seq: u64,
    pub changed_ratio: f32,
    pub elapsed_ms: u64,
}

/// Result of [`AutomationHost::clipboard_get`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostClipboard {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_png_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// Result of [`AutomationHost::upload_file`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostUploadResult {
    pub filename: String,
    pub bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Host abstraction implemented by `src/automation.rs` (and by mocks in unit tests).
///
/// All methods are strictly typed and never invoke a shell or external command.
pub trait AutomationHost: Send + Sync {
    /// Current monotonic VM checkpoint generation (0 when checkpoints are disabled).
    fn vm_generation(&self) -> u64 {
        0
    }

    fn ui_tree<'a>(
        &'a self,
        console_idx: u32,
        since_rev: Option<u64>,
        scope: &'a str,
    ) -> BoxFuture<'a, Result<HostUiTree, HostError>>;

    fn click<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        button: &'a str,
        count: u8,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    fn move_mouse<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    #[allow(clippy::too_many_arguments)]
    fn drag<'a>(
        &'a self,
        console_idx: u32,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: &'a str,
        steps: u16,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    fn scroll<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    fn key<'a>(
        &'a self,
        console_idx: u32,
        key: &'a str,
        action: &'a str,
        modifiers: &'a [String],
    ) -> BoxFuture<'a, Result<(), HostError>>;

    fn type_text<'a>(
        &'a self,
        console_idx: u32,
        text: &'a str,
        paste: bool,
        key_delay_ms: u64,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    /// Like [`Self::click`], forwarding an optional per-plan `humanize` override.
    #[allow(clippy::too_many_arguments)]
    fn click_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        button: &'a str,
        count: u8,
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.click(console_idx, x, y, button, count)
    }

    /// Like [`Self::move_mouse`], forwarding an optional per-plan `humanize` override.
    fn move_mouse_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.move_mouse(console_idx, x, y)
    }

    /// Like [`Self::drag`], forwarding an optional per-plan `humanize` override.
    #[allow(clippy::too_many_arguments)]
    fn drag_opt<'a>(
        &'a self,
        console_idx: u32,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: &'a str,
        steps: u16,
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.drag(console_idx, from_x, from_y, to_x, to_y, button, steps)
    }

    /// Like [`Self::scroll`], forwarding an optional per-plan `humanize` override.
    #[allow(clippy::too_many_arguments)]
    fn scroll_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.scroll(console_idx, x, y, dx, dy)
    }

    /// Like [`Self::key`], forwarding an optional per-plan `humanize` override.
    fn key_opt<'a>(
        &'a self,
        console_idx: u32,
        key: &'a str,
        action: &'a str,
        modifiers: &'a [String],
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.key(console_idx, key, action, modifiers)
    }

    /// Like [`Self::type_text`], forwarding an optional per-plan `humanize` override.
    fn type_text_opt<'a>(
        &'a self,
        console_idx: u32,
        text: &'a str,
        paste: bool,
        key_delay_ms: u64,
        _humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.type_text(console_idx, text, paste, key_delay_ms)
    }

    fn clipboard_set<'a>(
        &'a self,
        text: Option<&'a str>,
        image_png: Option<&'a [u8]>,
    ) -> BoxFuture<'a, Result<(), HostError>>;

    fn clipboard_get<'a>(&'a self) -> BoxFuture<'a, Result<HostClipboard, HostError>>;

    fn upload_file<'a>(
        &'a self,
        filename: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<HostUploadResult, HostError>>;

    fn wait_change<'a>(
        &'a self,
        console_idx: u32,
        since_seq: Option<u64>,
        timeout_ms: u64,
        threshold_pixels: u32,
    ) -> BoxFuture<'a, Result<HostWaitChange, HostError>>;

    fn wait_stable<'a>(
        &'a self,
        console_idx: u32,
        quiet_ms: u64,
        timeout_ms: u64,
        max_changed_ratio: f32,
    ) -> BoxFuture<'a, Result<HostWaitStable, HostError>>;

    fn find_template<'a>(
        &'a self,
        console_idx: u32,
        name: &'a str,
        threshold_milli: u16,
        max_matches: usize,
        region: Option<[i32; 4]>,
    ) -> BoxFuture<'a, Result<Vec<HostTemplateMatch>, HostError>>;

    fn release_all<'a>(&'a self, console_idx: u32) -> BoxFuture<'a, Result<(), HostError>>;

    /// Acquires the per-console execution lock held across `resume_plan`
    /// `state_hash` revalidation through resumed step dispatch (P0-4).
    ///
    /// Default implementation returns an unlocked ephemeral guard so unit-test
    /// mock hosts require no changes; production hosts override this with a
    /// shared per-console `Arc<tokio::sync::Mutex<()>>`.
    fn acquire_console_lock<'a>(
        &'a self,
        _console_idx: u32,
    ) -> BoxFuture<'a, Result<tokio::sync::OwnedMutexGuard<()>, HostError>> {
        Box::pin(async move { Ok(Arc::new(tokio::sync::Mutex::new(())).lock_owned().await) })
    }
}

// ---- Plan request / response schema ------------------------------------------------------------

fn default_left() -> String {
    "left".to_string()
}

fn default_one() -> u8 {
    1
}

fn default_one_usize() -> usize {
    1
}

fn default_true() -> bool {
    true
}

fn default_key_delay() -> u64 {
    5
}

fn default_tap() -> String {
    "tap".to_string()
}

fn default_drag_steps() -> u16 {
    8
}

fn default_wait_ms() -> u64 {
    3_000
}

fn default_quiet_ms() -> u64 {
    80
}

fn default_poll_ms() -> u64 {
    50
}

fn default_threshold_px() -> u32 {
    64
}

fn default_max_ratio() -> f32 {
    0.002
}

fn default_template_threshold() -> u16 {
    850
}

fn default_deadline_ms() -> u64 {
    DEFAULT_PLAN_DEADLINE_MS
}

/// Text matching strategy for `click_text`, `wait_text`, `assert_text`, and `branch`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextMatchMode {
    Exact,
    ExactInsensitive,
    #[default]
    Contains,
    ContainsSensitive,
    Prefix,
}

impl TextMatchMode {
    pub fn matches(self, haystack: &str, needle: &str) -> bool {
        match self {
            Self::Exact => haystack == needle,
            Self::ExactInsensitive => haystack.eq_ignore_ascii_case(needle),
            Self::Contains => haystack.to_lowercase().contains(&needle.to_lowercase()),
            Self::ContainsSensitive => haystack.contains(needle),
            Self::Prefix => haystack.to_lowercase().starts_with(&needle.to_lowercase()),
        }
    }
}

/// Policy applied when a perception-driven step matches multiple candidates or
/// falls below `min_confidence`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AmbiguityPolicy {
    #[default]
    NeedsDecision,
    Fail,
    First,
}

/// Bounded recovery action when a non-irreversible step fails.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OnFail {
    #[default]
    Abort,
    Continue,
    Jump {
        step: usize,
    },
    NeedsDecision,
}

/// Condition evaluated by [`StepAction::Branch`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BranchCondition {
    TextPresent {
        text: String,
        #[serde(default)]
        match_mode: TextMatchMode,
        #[serde(default)]
        min_confidence: Option<u16>,
    },
    ElementPresent {
        element_id: String,
    },
    StateMatches {
        #[serde(default)]
        epoch: Option<String>,
        #[serde(default)]
        state_hash: Option<String>,
    },
    TemplatePresent {
        name: String,
        #[serde(default = "default_template_threshold")]
        threshold_milli: u16,
    },
}

/// Declarative operation inside a [`PlanStep`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StepAction {
    Click {
        x: i32,
        y: i32,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default = "default_one")]
        count: u8,
    },
    ClickId {
        element_id: String,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default = "default_one")]
        count: u8,
        #[serde(default)]
        min_confidence: Option<u16>,
    },
    ClickText {
        text: String,
        #[serde(default, alias = "match")]
        match_mode: TextMatchMode,
        #[serde(default)]
        ambiguity_policy: AmbiguityPolicy,
        #[serde(default)]
        min_confidence: Option<u16>,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default = "default_one")]
        count: u8,
        #[serde(default)]
        role: Option<String>,
    },
    TypeInto {
        text: String,
        #[serde(default)]
        target_id: Option<String>,
        #[serde(default)]
        target_text: Option<String>,
        #[serde(default)]
        target_point: Option<[i32; 2]>,
        #[serde(default = "default_true")]
        paste: bool,
        #[serde(default = "default_key_delay")]
        key_delay_ms: u64,
        #[serde(default)]
        ambiguity_policy: AmbiguityPolicy,
        #[serde(default)]
        min_confidence: Option<u16>,
    },
    Key {
        key: String,
        #[serde(default = "default_tap")]
        action: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Scroll {
        x: i32,
        y: i32,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default = "default_drag_steps")]
        steps: u16,
    },
    ClipboardSet {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        image_png_base64: Option<String>,
    },
    ClipboardGet,
    Upload {
        filename: String,
        data_base64: String,
    },
    WaitChange {
        #[serde(default)]
        since_seq: Option<u64>,
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
        #[serde(default = "default_threshold_px")]
        threshold_pixels: u32,
    },
    WaitStable {
        #[serde(default = "default_quiet_ms")]
        quiet_ms: u64,
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
        #[serde(default = "default_max_ratio")]
        max_changed_ratio: f32,
    },
    WaitText {
        text: String,
        #[serde(default, alias = "match")]
        match_mode: TextMatchMode,
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
        #[serde(default = "default_poll_ms")]
        poll_ms: u64,
        #[serde(default)]
        min_confidence: Option<u16>,
    },
    FindTemplate {
        name: String,
        #[serde(default = "default_template_threshold")]
        threshold_milli: u16,
        #[serde(default = "default_one_usize")]
        max_matches: usize,
        #[serde(default)]
        region: Option<[i32; 4]>,
        #[serde(default)]
        click_match: bool,
        #[serde(default)]
        ambiguity_policy: AmbiguityPolicy,
    },
    AssertText {
        text: String,
        #[serde(default, alias = "match")]
        match_mode: TextMatchMode,
        #[serde(default)]
        negate: bool,
        #[serde(default)]
        min_confidence: Option<u16>,
    },
    AssertState {
        #[serde(default)]
        epoch: Option<String>,
        #[serde(default)]
        state_hash: Option<String>,
    },
    Branch {
        condition: BranchCondition,
        then_step: usize,
        #[serde(default)]
        else_step: Option<usize>,
    },
    Decide {
        reason: String,
        #[serde(default)]
        candidate_ids: Vec<String>,
        #[serde(default)]
        role: Option<String>,
    },
}

/// Envelope around a single step inside [`PlanRequest`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub console_idx: Option<u32>,
    #[serde(default)]
    pub irreversible: bool,
    #[serde(default)]
    pub on_fail: Option<OnFail>,
    #[serde(flatten)]
    pub action: StepAction,
}

/// Request body for `POST /api/v1/plan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanRequest {
    #[serde(default)]
    pub plan_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub expected_vm_generation: Option<u64>,
    #[serde(default)]
    pub console_idx: u32,
    #[serde(default = "default_deadline_ms")]
    pub deadline_ms: u64,
    #[serde(default)]
    pub humanize: Option<bool>,
    pub steps: Vec<PlanStep>,
}

/// Decision supplied by an external orchestrator / System-1 decision model on
/// `POST /api/v1/plan/resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DecisionAction {
    ChooseId { element_id: String },
    ChoosePoint { x: i32, y: i32 },
    Skip,
    Abort,
    OverrideStep { step: Box<PlanStep> },
}

/// Request body for `POST /api/v1/plan/resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumePlanRequest {
    pub resume_token: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub expected_vm_generation: Option<u64>,
    pub decision: DecisionAction,
}

/// Terminal or paused status of a micro-plan execution.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Completed,
    NeedsDecision,
    StateChanged,
    Failed,
    OutcomeUnknown,
    Aborted,
}

/// Candidate serialized in a `NEEDS_DECISION` payload (deliberately free of
/// model-specific choice labels so orchestrators can randomize neutral labels
/// for permutation invariance).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecisionCandidate {
    pub id: String,
    pub role: String,
    pub text: String,
    #[serde(rename = "box")]
    pub box_rect: [i32; 4],
    pub center: [i32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_conf: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vis_conf: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_conf: Option<u16>,
}

impl From<&HostUiElement> for DecisionCandidate {
    fn from(el: &HostUiElement) -> Self {
        Self {
            id: el.id.clone(),
            role: el.role.clone(),
            text: el.text.clone(),
            box_rect: el.box_rect,
            center: el.center(),
            ocr_conf: el.ocr_conf,
            vis_conf: el.vis_conf,
            track_conf: el.track_conf,
        }
    }
}

/// Per-step execution audit entry returned in [`PlanResponse::completed_steps`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutcome {
    pub step: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub op: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// Unified response for `POST /api/v1/plan` and `POST /api/v1/plan/resume`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanResponse {
    pub status: PlanStatus,
    pub plan_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<DecisionCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_diff: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    pub completed_steps: Vec<StepOutcome>,
    pub exec_ms: u64,
    pub paused_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Request validation / token lookup error mapped directly to HTTP status codes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanApiError {
    pub status_code: u16,
    pub code: String,
    pub message: String,
}

impl PlanApiError {
    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code: 400,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn invalid_token(message: impl Into<String>) -> Self {
        Self {
            status_code: 409,
            code: "invalid_resume_token".to_string(),
            message: message.into(),
        }
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code: 409,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn too_many_requests(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code: 429,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            status_code: 500,
            code: "internal_error".to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PlanApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.status_code, self.code, self.message)
    }
}

impl std::error::Error for PlanApiError {}

// ---- Engine state ------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PausedPlan {
    resume_token: String,
    exec_id: u64,
    session_id: String,
    plan_id: String,
    idempotency_key: Option<String>,
    default_console_idx: u32,
    steps: Vec<PlanStep>,
    step_idx: usize,
    iterations_used: usize,
    executed_irreversible_steps: HashSet<usize>,
    remaining_budget_ms: u64,
    completed_steps: Vec<StepOutcome>,
    exec_ms_so_far: u64,
    paused_ms_so_far: u64,
    paused_at: Instant,
    expires_at: Instant,
    epoch: String,
    rev: u64,
    state_hash: String,
    vm_generation: u64,
    humanize: Option<bool>,
}

#[derive(Debug, Clone)]
struct CachedIdempotency {
    session_id: String,
    key: String,
    response: PlanResponse,
    approx_bytes: usize,
    expires_at: Instant,
}

#[derive(Debug, Clone)]
struct InFlightIdempotency {
    exec_id: u64,
    session_id: String,
    key: String,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct EngineState {
    paused: VecDeque<PausedPlan>,
    idempotency: VecDeque<CachedIdempotency>,
    idempotency_bytes: usize,
    in_flight: VecDeque<InFlightIdempotency>,
    plan_seq: u64,
    exec_seq: u64,
}

/// Stateful micro-plan engine managing bounded paused checkpoints and
/// idempotency deduplication across requests.
#[derive(Debug)]
pub struct PlanEngine {
    state: Mutex<EngineState>,
    paused_ttl: Duration,
    idempotency_ttl: Duration,
}

impl Default for PlanEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanEngine {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(EngineState::default()),
            paused_ttl: PAUSED_PLAN_TTL,
            idempotency_ttl: IDEMPOTENCY_TTL,
        }
    }

    #[cfg(test)]
    fn with_ttls(paused_ttl: Duration, idempotency_ttl: Duration) -> Self {
        Self {
            state: Mutex::new(EngineState::default()),
            paused_ttl,
            idempotency_ttl,
        }
    }

    /// Returns the number of currently active (unexpired) paused plans.
    pub fn active_paused_count(&self) -> usize {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut st, now);
        st.paused.len()
    }

    /// Executes a new micro-plan from step 0.
    pub async fn execute_plan<H: AutomationHost + ?Sized>(
        &self,
        host: &H,
        req: PlanRequest,
    ) -> Result<PlanResponse, PlanApiError> {
        validate_plan_request(&req)?;

        if let Some(expected_gen) = req.expected_vm_generation {
            let current_gen = host.vm_generation();
            if expected_gen != current_gen {
                return Err(PlanApiError::conflict(
                    "vm_generation_mismatch",
                    format!(
                        "stale expected_vm_generation {expected_gen} (current is {current_gen})"
                    ),
                ));
            }
        }

        let session_id = req.session_id.clone().unwrap_or_default();

        let (exec_id, plan_id) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            prune_expired(&mut st, now);
            st.exec_seq = st.exec_seq.saturating_add(1);
            let exec_id = st.exec_seq;

            if let Some(ref idem_key) = req.idempotency_key {
                if let Some(cached) = st
                    .idempotency
                    .iter()
                    .find(|c| c.session_id == session_id && c.key == *idem_key)
                {
                    return Ok(cached.response.clone());
                }
                if st
                    .in_flight
                    .iter()
                    .any(|f| f.session_id == session_id && f.key == *idem_key)
                {
                    return Err(PlanApiError::conflict(
                        "idempotency_in_progress",
                        "a plan with this idempotency_key is already running or paused",
                    ));
                }
                // P0-5: never evict active in-flight reservations; reject at capacity.
                if st.in_flight.len() >= MAX_IDEMPOTENCY_ENTRIES {
                    return Err(PlanApiError::too_many_requests(
                        "idempotency_capacity_exceeded",
                        "too many active in-flight idempotent plans",
                    ));
                }
                st.in_flight.push_back(InFlightIdempotency {
                    exec_id,
                    session_id: session_id.clone(),
                    key: idem_key.clone(),
                    expires_at: now + Duration::from_millis(req.deadline_ms) + self.paused_ttl,
                });
            }

            let plan_id = match req.plan_id {
                Some(id) if !id.trim().is_empty() => id,
                _ => {
                    st.plan_seq = st.plan_seq.saturating_add(1);
                    format!("plan-{}", st.plan_seq)
                }
            };
            (exec_id, plan_id)
        };

        let ctx = RunContext {
            exec_id,
            session_id,
            plan_id,
            idempotency_key: req.idempotency_key,
            default_console_idx: req.console_idx,
            steps: req.steps,
            step_idx: 0,
            iterations_used: 0,
            executed_irreversible_steps: HashSet::new(),
            budget_ms: req.deadline_ms,
            completed_steps: Vec::new(),
            exec_ms_so_far: 0,
            paused_ms_so_far: 0,
            last_rev: None,
            humanize: req.humanize,
        };

        self.run_from(host, ctx, None).await
    }

    /// Resumes a previously paused `NEEDS_DECISION` plan after atomically
    /// revalidating its token, session binding, TTL, and `state_hash`.
    pub async fn resume_plan<H: AutomationHost + ?Sized>(
        &self,
        host: &H,
        req: ResumePlanRequest,
    ) -> Result<PlanResponse, PlanApiError> {
        if req.resume_token.is_empty() || req.resume_token.len() > 128 {
            return Err(PlanApiError::invalid_token(
                "resume_token missing or malformed",
            ));
        }
        let caller_session = req.session_id.unwrap_or_default();

        let current_gen = host.vm_generation();
        if let Some(expected_gen) = req.expected_vm_generation
            && expected_gen != current_gen
        {
            return Err(PlanApiError::conflict(
                "vm_generation_mismatch",
                format!("stale expected_vm_generation {expected_gen} (current is {current_gen})"),
            ));
        }

        let (paused, now) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            prune_expired(&mut st, now);

            // Constant-time scan over all active paused tokens so timing does
            // not reveal token prefixes or list position.
            let mut matched_idx: Option<usize> = None;
            for (idx, entry) in st.paused.iter().enumerate() {
                if ct_eq(entry.resume_token.as_bytes(), req.resume_token.as_bytes()) {
                    matched_idx = Some(idx);
                }
            }
            let Some(idx) = matched_idx else {
                return Err(PlanApiError::invalid_token(
                    "resume_token unknown, expired, or already consumed",
                ));
            };
            if st.paused[idx].session_id != caller_session {
                return Err(PlanApiError::invalid_token(
                    "resume_token unknown, expired, or already consumed",
                ));
            }
            // Single-use: consume immediately before performing any async I/O.
            let paused = st.paused.remove(idx).expect("matched index must exist");
            if paused.vm_generation != current_gen {
                st.in_flight.retain(|f| f.exec_id != paused.exec_id);
                return Err(PlanApiError::conflict(
                    "vm_generation_mismatch",
                    format!(
                        "VM checkpoint generation changed since plan paused (paused={}, current={current_gen})",
                        paused.vm_generation
                    ),
                ));
            }
            // P0-5: renew active in-flight reservation TTL on resume.
            if let Some(ref idem_key) = paused.idempotency_key {
                let new_exp =
                    now + Duration::from_millis(paused.remaining_budget_ms) + self.paused_ttl;
                if let Some(entry) = st.in_flight.iter_mut().find(|f| {
                    f.exec_id == paused.exec_id
                        && f.session_id == paused.session_id
                        && f.key == *idem_key
                }) {
                    entry.expires_at = new_exp;
                }
            }
            (paused, now)
        };

        let delta_paused_ms = now
            .saturating_duration_since(paused.paused_at)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        let total_paused_ms = paused.paused_ms_so_far.saturating_add(delta_paused_ms);

        if matches!(req.decision, DecisionAction::Abort) {
            let resp = PlanResponse {
                status: PlanStatus::Aborted,
                plan_id: paused.plan_id.clone(),
                step: Some(paused.step_idx),
                reason: Some("aborted_by_decision".to_string()),
                candidates: Vec::new(),
                ui_diff: None,
                epoch: Some(paused.epoch),
                rev: Some(paused.rev),
                screen_hash: None,
                state_hash: Some(paused.state_hash),
                resume_token: None,
                completed_steps: paused.completed_steps,
                exec_ms: paused.exec_ms_so_far,
                paused_ms: total_paused_ms,
                error: None,
            };
            self.record_idempotency(
                paused.exec_id,
                &paused.session_id,
                paused.idempotency_key.as_deref(),
                &resp,
            );
            return Ok(resp);
        }

        let revalidate_start = Instant::now();
        let step_console = paused
            .steps
            .get(paused.step_idx)
            .and_then(|s| s.console_idx)
            .unwrap_or(paused.default_console_idx);
        let reval_budget = Duration::from_millis(paused.remaining_budget_ms.max(1));

        // P0-4: acquire per-console execution lock BEFORE state_hash revalidation
        // and hold it continuously through resumed step dispatch.
        let console_guard =
            match tokio::time::timeout(reval_budget, host.acquire_console_lock(step_console)).await
            {
                Ok(Ok(g)) => g,
                Ok(Err(e)) => {
                    self.release_in_flight(
                        paused.exec_id,
                        &paused.session_id,
                        paused.idempotency_key.as_deref(),
                    );
                    return Err(PlanApiError::internal(format!(
                        "console lock acquisition failed: {e}"
                    )));
                }
                Err(_) => {
                    let reval_ms = revalidate_start.elapsed().as_millis() as u64;
                    let resp = PlanResponse {
                        status: PlanStatus::Failed,
                        plan_id: paused.plan_id.clone(),
                        step: Some(paused.step_idx),
                        reason: Some("deadline_exceeded".to_string()),
                        candidates: Vec::new(),
                        ui_diff: None,
                        epoch: Some(paused.epoch),
                        rev: Some(paused.rev),
                        screen_hash: None,
                        state_hash: Some(paused.state_hash),
                        resume_token: None,
                        completed_steps: paused.completed_steps,
                        exec_ms: paused.exec_ms_so_far.saturating_add(reval_ms),
                        paused_ms: total_paused_ms,
                        error: Some("plan deadline exceeded waiting for console lock".to_string()),
                    };
                    self.record_idempotency(
                        paused.exec_id,
                        &paused.session_id,
                        paused.idempotency_key.as_deref(),
                        &resp,
                    );
                    return Ok(resp);
                }
            };

        let rem_after_lock = reval_budget
            .saturating_sub(revalidate_start.elapsed())
            .max(Duration::from_millis(1));
        let fresh_tree = match tokio::time::timeout(
            rem_after_lock,
            host.ui_tree(step_console, Some(paused.rev), "active"),
        )
        .await
        {
            Ok(Ok(tree)) => tree,
            Ok(Err(e)) => {
                self.release_in_flight(
                    paused.exec_id,
                    &paused.session_id,
                    paused.idempotency_key.as_deref(),
                );
                return Err(PlanApiError::internal(format!(
                    "state revalidation failed: {e}"
                )));
            }
            Err(_) => {
                let reval_ms = revalidate_start.elapsed().as_millis() as u64;
                let resp = PlanResponse {
                    status: PlanStatus::Failed,
                    plan_id: paused.plan_id.clone(),
                    step: Some(paused.step_idx),
                    reason: Some("deadline_exceeded".to_string()),
                    candidates: Vec::new(),
                    ui_diff: None,
                    epoch: Some(paused.epoch),
                    rev: Some(paused.rev),
                    screen_hash: None,
                    state_hash: Some(paused.state_hash),
                    resume_token: None,
                    completed_steps: paused.completed_steps,
                    exec_ms: paused.exec_ms_so_far.saturating_add(reval_ms),
                    paused_ms: total_paused_ms,
                    error: Some("plan deadline exceeded during state revalidation".to_string()),
                };
                self.record_idempotency(
                    paused.exec_id,
                    &paused.session_id,
                    paused.idempotency_key.as_deref(),
                    &resp,
                );
                return Ok(resp);
            }
        };
        let reval_ms = revalidate_start.elapsed().as_millis() as u64;
        let exec_ms_now = paused.exec_ms_so_far.saturating_add(reval_ms);

        // Atomic checkpoint revalidation: reject stale decisions if epoch or
        // semantic state_hash drifted while paused.
        if fresh_tree.epoch != paused.epoch || fresh_tree.state_hash != paused.state_hash {
            let resp = PlanResponse {
                status: PlanStatus::StateChanged,
                plan_id: paused.plan_id.clone(),
                step: Some(paused.step_idx),
                reason: Some("state_hash_changed".to_string()),
                candidates: Vec::new(),
                ui_diff: Some(fresh_tree.diff),
                epoch: Some(fresh_tree.epoch),
                rev: Some(fresh_tree.rev),
                screen_hash: Some(fresh_tree.screen_hash),
                state_hash: Some(fresh_tree.state_hash),
                resume_token: None,
                completed_steps: paused.completed_steps,
                exec_ms: exec_ms_now,
                paused_ms: total_paused_ms,
                error: Some("UI state mutated while plan was paused".to_string()),
            };
            self.record_idempotency(
                paused.exec_id,
                &paused.session_id,
                paused.idempotency_key.as_deref(),
                &resp,
            );
            return Ok(resp);
        }

        let mut steps = paused.steps;
        let mut step_idx = paused.step_idx;
        let mut completed_steps = paused.completed_steps;

        match req.decision {
            DecisionAction::Skip => {
                let skipped_op = steps
                    .get(step_idx)
                    .map(|s| op_name(&s.action).to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let skipped_id = steps.get(step_idx).and_then(|s| s.id.clone());
                completed_steps.push(StepOutcome {
                    step: step_idx,
                    id: skipped_id,
                    op: skipped_op,
                    ok: true,
                    elapsed_ms: 0,
                    detail: Some(json!({ "skipped_by_decision": true })),
                });
                step_idx = step_idx.saturating_add(1);
            }
            DecisionAction::ChooseId { element_id } => {
                if let Some(step) = steps.get_mut(step_idx) {
                    apply_choose_id(step, element_id);
                }
            }
            DecisionAction::ChoosePoint { x, y } => {
                if let Some(step) = steps.get_mut(step_idx) {
                    apply_choose_point(step, x, y);
                }
            }
            DecisionAction::OverrideStep {
                step: mut replacement,
            } => {
                if let Some(c) = replacement.console_idx
                    && c != step_console
                {
                    self.release_in_flight(
                        paused.exec_id,
                        &paused.session_id,
                        paused.idempotency_key.as_deref(),
                    );
                    return Err(PlanApiError::bad_request(
                        "console_mismatch",
                        format!(
                            "override_step console_idx ({c}) does not match paused checkpoint console_idx ({step_console})"
                        ),
                    ));
                }
                replacement.console_idx = Some(step_console);
                // P0-6: preserve irreversible flag across OverrideStep.
                if let Some(orig) = steps.get(step_idx) {
                    replacement.irreversible |= orig.irreversible;
                }
                if let Err(err) = validate_step(&replacement, steps.len()) {
                    self.release_in_flight(
                        paused.exec_id,
                        &paused.session_id,
                        paused.idempotency_key.as_deref(),
                    );
                    return Err(err);
                }
                if let Some(slot) = steps.get_mut(step_idx) {
                    *slot = *replacement;
                }
            }
            DecisionAction::Abort => unreachable!("handled above"),
        }

        let ctx = RunContext {
            exec_id: paused.exec_id,
            session_id: paused.session_id,
            plan_id: paused.plan_id,
            idempotency_key: paused.idempotency_key,
            default_console_idx: paused.default_console_idx,
            steps,
            step_idx,
            iterations_used: paused.iterations_used,
            executed_irreversible_steps: paused.executed_irreversible_steps,
            budget_ms: paused.remaining_budget_ms.saturating_sub(reval_ms),
            completed_steps,
            exec_ms_so_far: exec_ms_now,
            paused_ms_so_far: total_paused_ms,
            last_rev: Some(fresh_tree.rev),
            humanize: paused.humanize,
        };

        self.run_from(host, ctx, Some((step_console, console_guard)))
            .await
    }

    async fn run_from<H: AutomationHost + ?Sized>(
        &self,
        host: &H,
        mut ctx: RunContext,
        mut held_lock: Option<(u32, tokio::sync::OwnedMutexGuard<()>)>,
    ) -> Result<PlanResponse, PlanApiError> {
        let run_start = Instant::now();
        let deadline = run_start + Duration::from_millis(ctx.budget_ms);

        while ctx.step_idx < ctx.steps.len() {
            if ctx.iterations_used >= MAX_EXECUTED_ITERATIONS {
                drop(held_lock);
                let exec_ms = ctx
                    .exec_ms_so_far
                    .saturating_add(run_start.elapsed().as_millis() as u64);
                let resp = PlanResponse {
                    status: PlanStatus::Failed,
                    plan_id: ctx.plan_id.clone(),
                    step: Some(ctx.step_idx),
                    reason: Some("max_iterations_exceeded".to_string()),
                    candidates: Vec::new(),
                    ui_diff: None,
                    epoch: None,
                    rev: ctx.last_rev,
                    screen_hash: None,
                    state_hash: None,
                    resume_token: None,
                    completed_steps: ctx.completed_steps,
                    exec_ms,
                    paused_ms: ctx.paused_ms_so_far,
                    error: Some(format!(
                        "plan exceeded MAX_EXECUTED_ITERATIONS ({MAX_EXECUTED_ITERATIONS})"
                    )),
                };
                self.record_idempotency(
                    ctx.exec_id,
                    &ctx.session_id,
                    ctx.idempotency_key.as_deref(),
                    &resp,
                );
                return Ok(resp);
            }

            let now = Instant::now();
            if now >= deadline {
                drop(held_lock);
                let exec_ms = ctx
                    .exec_ms_so_far
                    .saturating_add(run_start.elapsed().as_millis() as u64);
                let resp = PlanResponse {
                    status: PlanStatus::Failed,
                    plan_id: ctx.plan_id.clone(),
                    step: Some(ctx.step_idx),
                    reason: Some("deadline_exceeded".to_string()),
                    candidates: Vec::new(),
                    ui_diff: None,
                    epoch: None,
                    rev: ctx.last_rev,
                    screen_hash: None,
                    state_hash: None,
                    resume_token: None,
                    completed_steps: ctx.completed_steps,
                    exec_ms,
                    paused_ms: ctx.paused_ms_so_far,
                    error: Some("plan deadline exceeded".to_string()),
                };
                self.record_idempotency(
                    ctx.exec_id,
                    &ctx.session_id,
                    ctx.idempotency_key.as_deref(),
                    &resp,
                );
                return Ok(resp);
            }

            ctx.iterations_used += 1;
            let step = ctx.steps[ctx.step_idx].clone();
            let console_idx = step.console_idx.unwrap_or(ctx.default_console_idx);

            // P0-6: enforce at-most-once execution for irreversible steps across
            // branch / on_fail jumps and pause/resume cycles.
            if step.irreversible && ctx.executed_irreversible_steps.contains(&ctx.step_idx) {
                release_all_bounded(host, console_idx).await;
                drop(held_lock);
                let exec_ms = ctx
                    .exec_ms_so_far
                    .saturating_add(run_start.elapsed().as_millis() as u64);
                let resp = PlanResponse {
                    status: PlanStatus::Failed,
                    plan_id: ctx.plan_id.clone(),
                    step: Some(ctx.step_idx),
                    reason: Some("irreversible_repeat_blocked".to_string()),
                    candidates: Vec::new(),
                    ui_diff: None,
                    epoch: None,
                    rev: ctx.last_rev,
                    screen_hash: None,
                    state_hash: None,
                    resume_token: None,
                    completed_steps: ctx.completed_steps,
                    exec_ms,
                    paused_ms: ctx.paused_ms_so_far,
                    error: Some(format!(
                        "refused to re-execute irreversible step {}",
                        ctx.step_idx
                    )),
                };
                self.record_idempotency(
                    ctx.exec_id,
                    &ctx.session_id,
                    ctx.idempotency_key.as_deref(),
                    &resp,
                );
                return Ok(resp);
            }

            let step_start = Instant::now();
            let remaining_ms = deadline.saturating_duration_since(now).as_millis() as u64;

            // P0-4: ensure we hold the per-console execution lock for `console_idx`.
            let needs_lock = held_lock.as_ref().is_none_or(|(c, _)| *c != console_idx);
            if needs_lock {
                drop(held_lock.take());
                match tokio::time::timeout(
                    Duration::from_millis(remaining_ms.max(1)),
                    host.acquire_console_lock(console_idx),
                )
                .await
                {
                    Ok(Ok(guard)) => held_lock = Some((console_idx, guard)),
                    Ok(Err(e)) => {
                        self.release_in_flight(
                            ctx.exec_id,
                            &ctx.session_id,
                            ctx.idempotency_key.as_deref(),
                        );
                        return Err(PlanApiError::internal(format!(
                            "console lock acquisition failed: {e}"
                        )));
                    }
                    Err(_) => {
                        let exec_ms = ctx
                            .exec_ms_so_far
                            .saturating_add(run_start.elapsed().as_millis() as u64);
                        let resp = PlanResponse {
                            status: PlanStatus::Failed,
                            plan_id: ctx.plan_id.clone(),
                            step: Some(ctx.step_idx),
                            reason: Some("deadline_exceeded".to_string()),
                            candidates: Vec::new(),
                            ui_diff: None,
                            epoch: None,
                            rev: ctx.last_rev,
                            screen_hash: None,
                            state_hash: None,
                            resume_token: None,
                            completed_steps: ctx.completed_steps,
                            exec_ms,
                            paused_ms: ctx.paused_ms_so_far,
                            error: Some(
                                "plan deadline exceeded waiting for console lock".to_string(),
                            ),
                        };
                        self.record_idempotency(
                            ctx.exec_id,
                            &ctx.session_id,
                            ctx.idempotency_key.as_deref(),
                            &resp,
                        );
                        return Ok(resp);
                    }
                }
            }

            if step.irreversible {
                ctx.executed_irreversible_steps.insert(ctx.step_idx);
            }

            let rem_step_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64;
            let outcome = match tokio::time::timeout(
                Duration::from_millis(rem_step_ms.max(1)),
                execute_single_step(
                    host,
                    &step,
                    console_idx,
                    rem_step_ms,
                    ctx.humanize,
                    &mut ctx.last_rev,
                ),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => {
                    StepExec::Failed(HostError::timeout("step execution exceeded plan deadline"))
                }
            };
            let step_elapsed = step_start.elapsed().as_millis() as u64;

            match outcome {
                StepExec::Done { next_step, detail } => {
                    ctx.completed_steps.push(StepOutcome {
                        step: ctx.step_idx,
                        id: step.id.clone(),
                        op: op_name(&step.action).to_string(),
                        ok: true,
                        elapsed_ms: step_elapsed,
                        detail: bound_step_detail(detail),
                    });
                    ctx.step_idx = next_step.unwrap_or(ctx.step_idx + 1);
                }
                StepExec::Pause {
                    reason,
                    candidates,
                    tree,
                } => {
                    // Step paused BEFORE performing the irreversible action, so
                    // allow it to execute once resumed.
                    if step.irreversible {
                        ctx.executed_irreversible_steps.remove(&ctx.step_idx);
                    }
                    // Release any held modifiers/buttons cleanly before handing
                    // control back to the caller, then drop the console lock.
                    release_all_bounded(host, console_idx).await;
                    drop(held_lock);
                    let elapsed_this_run = run_start.elapsed().as_millis() as u64;
                    let exec_ms = ctx.exec_ms_so_far.saturating_add(elapsed_this_run);
                    let remaining_budget_ms = ctx.budget_ms.saturating_sub(elapsed_this_run);
                    let token = generate_resume_token()?;
                    let pause_now = Instant::now();

                    let paused_entry = PausedPlan {
                        resume_token: token.clone(),
                        exec_id: ctx.exec_id,
                        session_id: ctx.session_id.clone(),
                        plan_id: ctx.plan_id.clone(),
                        idempotency_key: ctx.idempotency_key.clone(),
                        default_console_idx: ctx.default_console_idx,
                        steps: ctx.steps,
                        step_idx: ctx.step_idx,
                        iterations_used: ctx.iterations_used,
                        executed_irreversible_steps: ctx.executed_irreversible_steps,
                        remaining_budget_ms,
                        completed_steps: ctx.completed_steps.clone(),
                        exec_ms_so_far: exec_ms,
                        paused_ms_so_far: ctx.paused_ms_so_far,
                        paused_at: pause_now,
                        expires_at: pause_now + self.paused_ttl,
                        epoch: tree.epoch.clone(),
                        rev: tree.rev,
                        state_hash: tree.state_hash.clone(),
                        vm_generation: host.vm_generation(),
                        humanize: ctx.humanize,
                    };

                    {
                        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        prune_expired(&mut st, pause_now);
                        // P0-5: renew active in-flight reservation TTL on pause and
                        // atomically release reservation if an older paused plan is evicted.
                        if let Some(ref idem_key) = paused_entry.idempotency_key {
                            let new_exp = pause_now + self.paused_ttl + Duration::from_secs(1);
                            if let Some(entry) = st.in_flight.iter_mut().find(|f| {
                                f.exec_id == paused_entry.exec_id
                                    && f.session_id == paused_entry.session_id
                                    && f.key == *idem_key
                            }) {
                                entry.expires_at = new_exp;
                            }
                        }
                        while st.paused.len() >= MAX_ACTIVE_PAUSED_PLANS {
                            if let Some(evicted) = st.paused.pop_front() {
                                st.in_flight.retain(|f| f.exec_id != evicted.exec_id);
                            }
                        }
                        st.paused.push_back(paused_entry);
                    }

                    return Ok(PlanResponse {
                        status: PlanStatus::NeedsDecision,
                        plan_id: ctx.plan_id,
                        step: Some(ctx.step_idx),
                        reason: Some(reason),
                        candidates,
                        ui_diff: Some(tree.diff),
                        epoch: Some(tree.epoch),
                        rev: Some(tree.rev),
                        screen_hash: Some(tree.screen_hash),
                        state_hash: Some(tree.state_hash),
                        resume_token: Some(token),
                        completed_steps: ctx.completed_steps,
                        exec_ms,
                        paused_ms: ctx.paused_ms_so_far,
                        error: None,
                    });
                }
                StepExec::Failed(err) => {
                    // Always release held buttons/modifiers on step timeout so
                    // cancelled humanized clicks/drags/keys never stick down in
                    // the guest even when `on_fail` continues or branches.
                    if err.timed_out {
                        release_all_bounded(host, console_idx).await;
                    }
                    ctx.completed_steps.push(StepOutcome {
                        step: ctx.step_idx,
                        id: step.id.clone(),
                        op: op_name(&step.action).to_string(),
                        ok: false,
                        elapsed_ms: step_elapsed,
                        detail: bound_step_detail(Some(json!({
                            "code": err.code,
                            "message": err.message,
                            "timed_out": err.timed_out,
                        }))),
                    });

                    // Irreversible action timeout must NEVER blind-retry or jump
                    // to a fallback — surface `outcome_unknown` immediately.
                    if step.irreversible && err.timed_out {
                        release_all_bounded(host, console_idx).await;
                        drop(held_lock);
                        let exec_ms = ctx
                            .exec_ms_so_far
                            .saturating_add(run_start.elapsed().as_millis() as u64);
                        let resp = PlanResponse {
                            status: PlanStatus::OutcomeUnknown,
                            plan_id: ctx.plan_id.clone(),
                            step: Some(ctx.step_idx),
                            reason: Some("irreversible_timeout".to_string()),
                            candidates: Vec::new(),
                            ui_diff: None,
                            epoch: None,
                            rev: ctx.last_rev,
                            screen_hash: None,
                            state_hash: None,
                            resume_token: None,
                            completed_steps: ctx.completed_steps,
                            exec_ms,
                            paused_ms: ctx.paused_ms_so_far,
                            error: Some(err.message),
                        };
                        self.record_idempotency(
                            ctx.exec_id,
                            &ctx.session_id,
                            ctx.idempotency_key.as_deref(),
                            &resp,
                        );
                        return Ok(resp);
                    }

                    match step.on_fail.unwrap_or_default() {
                        OnFail::Continue => {
                            ctx.step_idx += 1;
                        }
                        OnFail::Jump { step: target } => {
                            ctx.step_idx = target;
                        }
                        OnFail::NeedsDecision => {
                            release_all_bounded(host, console_idx).await;
                            let rem_now = deadline
                                .saturating_duration_since(Instant::now())
                                .max(Duration::from_millis(1));
                            let tree = match tokio::time::timeout(
                                rem_now,
                                host.ui_tree(console_idx, ctx.last_rev, "active"),
                            )
                            .await
                            {
                                Ok(Ok(t)) => t,
                                Ok(Err(e)) => {
                                    drop(held_lock);
                                    self.release_in_flight(
                                        ctx.exec_id,
                                        &ctx.session_id,
                                        ctx.idempotency_key.as_deref(),
                                    );
                                    return Err(PlanApiError::internal(format!(
                                        "ui_tree failed during on_fail escalation: {e}"
                                    )));
                                }
                                Err(_) => {
                                    drop(held_lock);
                                    let exec_ms = ctx
                                        .exec_ms_so_far
                                        .saturating_add(run_start.elapsed().as_millis() as u64);
                                    let resp = PlanResponse {
                                        status: PlanStatus::Failed,
                                        plan_id: ctx.plan_id.clone(),
                                        step: Some(ctx.step_idx),
                                        reason: Some("deadline_exceeded".to_string()),
                                        candidates: Vec::new(),
                                        ui_diff: None,
                                        epoch: None,
                                        rev: ctx.last_rev,
                                        screen_hash: None,
                                        state_hash: None,
                                        resume_token: None,
                                        completed_steps: ctx.completed_steps,
                                        exec_ms,
                                        paused_ms: ctx.paused_ms_so_far,
                                        error: Some(
                                            "plan deadline exceeded during on_fail escalation"
                                                .to_string(),
                                        ),
                                    };
                                    self.record_idempotency(
                                        ctx.exec_id,
                                        &ctx.session_id,
                                        ctx.idempotency_key.as_deref(),
                                        &resp,
                                    );
                                    return Ok(resp);
                                }
                            };
                            drop(held_lock);
                            let elapsed_this_run = run_start.elapsed().as_millis() as u64;
                            let exec_ms = ctx.exec_ms_so_far.saturating_add(elapsed_this_run);
                            let remaining_budget_ms =
                                ctx.budget_ms.saturating_sub(elapsed_this_run);
                            let token = generate_resume_token()?;
                            let pause_now = Instant::now();
                            let candidates: Vec<DecisionCandidate> =
                                tree.elements.iter().map(DecisionCandidate::from).collect();

                            let paused_entry = PausedPlan {
                                resume_token: token.clone(),
                                exec_id: ctx.exec_id,
                                session_id: ctx.session_id.clone(),
                                plan_id: ctx.plan_id.clone(),
                                idempotency_key: ctx.idempotency_key.clone(),
                                default_console_idx: ctx.default_console_idx,
                                steps: ctx.steps,
                                step_idx: ctx.step_idx,
                                iterations_used: ctx.iterations_used,
                                executed_irreversible_steps: ctx.executed_irreversible_steps,
                                remaining_budget_ms,
                                completed_steps: ctx.completed_steps.clone(),
                                exec_ms_so_far: exec_ms,
                                paused_ms_so_far: ctx.paused_ms_so_far,
                                paused_at: pause_now,
                                expires_at: pause_now + self.paused_ttl,
                                epoch: tree.epoch.clone(),
                                rev: tree.rev,
                                state_hash: tree.state_hash.clone(),
                                vm_generation: host.vm_generation(),
                                humanize: ctx.humanize,
                            };

                            {
                                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                                prune_expired(&mut st, pause_now);
                                if let Some(ref idem_key) = paused_entry.idempotency_key {
                                    let new_exp =
                                        pause_now + self.paused_ttl + Duration::from_secs(1);
                                    if let Some(entry) = st.in_flight.iter_mut().find(|f| {
                                        f.exec_id == paused_entry.exec_id
                                            && f.session_id == paused_entry.session_id
                                            && f.key == *idem_key
                                    }) {
                                        entry.expires_at = new_exp;
                                    }
                                }
                                while st.paused.len() >= MAX_ACTIVE_PAUSED_PLANS {
                                    if let Some(evicted) = st.paused.pop_front() {
                                        st.in_flight.retain(|f| f.exec_id != evicted.exec_id);
                                    }
                                }
                                st.paused.push_back(paused_entry);
                            }

                            return Ok(PlanResponse {
                                status: PlanStatus::NeedsDecision,
                                plan_id: ctx.plan_id,
                                step: Some(ctx.step_idx),
                                reason: Some("step_failed".to_string()),
                                candidates,
                                ui_diff: Some(tree.diff),
                                epoch: Some(tree.epoch),
                                rev: Some(tree.rev),
                                screen_hash: Some(tree.screen_hash),
                                state_hash: Some(tree.state_hash),
                                resume_token: Some(token),
                                completed_steps: ctx.completed_steps,
                                exec_ms,
                                paused_ms: ctx.paused_ms_so_far,
                                error: Some(err.message),
                            });
                        }
                        OnFail::Abort => {
                            release_all_bounded(host, console_idx).await;
                            drop(held_lock);
                            let exec_ms = ctx
                                .exec_ms_so_far
                                .saturating_add(run_start.elapsed().as_millis() as u64);
                            let resp = PlanResponse {
                                status: PlanStatus::Failed,
                                plan_id: ctx.plan_id.clone(),
                                step: Some(ctx.step_idx),
                                reason: Some(err.code),
                                candidates: Vec::new(),
                                ui_diff: None,
                                epoch: None,
                                rev: ctx.last_rev,
                                screen_hash: None,
                                state_hash: None,
                                resume_token: None,
                                completed_steps: ctx.completed_steps,
                                exec_ms,
                                paused_ms: ctx.paused_ms_so_far,
                                error: Some(err.message),
                            };
                            self.record_idempotency(
                                ctx.exec_id,
                                &ctx.session_id,
                                ctx.idempotency_key.as_deref(),
                                &resp,
                            );
                            return Ok(resp);
                        }
                    }
                }
            }
        }

        drop(held_lock);
        let exec_ms = ctx
            .exec_ms_so_far
            .saturating_add(run_start.elapsed().as_millis() as u64);
        let resp = PlanResponse {
            status: PlanStatus::Completed,
            plan_id: ctx.plan_id.clone(),
            step: None,
            reason: None,
            candidates: Vec::new(),
            ui_diff: None,
            epoch: None,
            rev: ctx.last_rev,
            screen_hash: None,
            state_hash: None,
            resume_token: None,
            completed_steps: ctx.completed_steps,
            exec_ms,
            paused_ms: ctx.paused_ms_so_far,
            error: None,
        };
        self.record_idempotency(
            ctx.exec_id,
            &ctx.session_id,
            ctx.idempotency_key.as_deref(),
            &resp,
        );
        Ok(resp)
    }

    fn release_in_flight(&self, exec_id: u64, session_id: &str, key: Option<&str>) {
        let Some(key) = key else {
            return;
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight
            .retain(|f| !(f.exec_id == exec_id && f.session_id == session_id && f.key == key));
    }

    fn record_idempotency(
        &self,
        exec_id: u64,
        session_id: &str,
        key: Option<&str>,
        response: &PlanResponse,
    ) {
        let Some(key) = key else {
            return;
        };
        let approx_bytes = serde_json::to_vec(response)
            .map(|v| v.len())
            .unwrap_or(1024);
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut st, now);
        st.in_flight
            .retain(|f| !(f.exec_id == exec_id && f.session_id == session_id && f.key == key));
        let mut removed_bytes = 0usize;
        st.idempotency.retain(|c| {
            if c.session_id == session_id && c.key == key {
                removed_bytes = removed_bytes.saturating_add(c.approx_bytes);
                false
            } else {
                true
            }
        });
        st.idempotency_bytes = st.idempotency_bytes.saturating_sub(removed_bytes);

        // P0-7: enforce both entry-count and aggregate byte budgets.
        if approx_bytes > MAX_IDEMPOTENCY_CACHE_BYTES {
            return;
        }
        while st.idempotency.len() >= MAX_IDEMPOTENCY_ENTRIES
            || st.idempotency_bytes.saturating_add(approx_bytes) > MAX_IDEMPOTENCY_CACHE_BYTES
        {
            if let Some(evicted) = st.idempotency.pop_front() {
                st.idempotency_bytes = st.idempotency_bytes.saturating_sub(evicted.approx_bytes);
            } else {
                break;
            }
        }
        st.idempotency_bytes = st.idempotency_bytes.saturating_add(approx_bytes);
        st.idempotency.push_back(CachedIdempotency {
            session_id: session_id.to_string(),
            key: key.to_string(),
            response: response.clone(),
            approx_bytes,
            expires_at: now + self.idempotency_ttl,
        });
    }
}

struct RunContext {
    exec_id: u64,
    session_id: String,
    plan_id: String,
    idempotency_key: Option<String>,
    default_console_idx: u32,
    steps: Vec<PlanStep>,
    step_idx: usize,
    iterations_used: usize,
    executed_irreversible_steps: HashSet<usize>,
    budget_ms: u64,
    completed_steps: Vec<StepOutcome>,
    exec_ms_so_far: u64,
    paused_ms_so_far: u64,
    last_rev: Option<u64>,
    humanize: Option<bool>,
}

enum StepExec {
    Done {
        next_step: Option<usize>,
        detail: Option<Value>,
    },
    Pause {
        reason: String,
        candidates: Vec<DecisionCandidate>,
        tree: HostUiTree,
    },
    Failed(HostError),
}

// ---- Step execution ----------------------------------------------------------------------------

async fn execute_single_step<H: AutomationHost + ?Sized>(
    host: &H,
    step: &PlanStep,
    console_idx: u32,
    remaining_ms: u64,
    humanize: Option<bool>,
    last_rev: &mut Option<u64>,
) -> StepExec {
    match &step.action {
        StepAction::Click {
            x,
            y,
            button,
            count,
        } => match host
            .click_opt(console_idx, *x, *y, button, *count, humanize)
            .await
        {
            Ok(()) => StepExec::Done {
                next_step: None,
                detail: Some(json!({ "x": x, "y": y, "button": button, "count": count })),
            },
            Err(e) => StepExec::Failed(e),
        },

        StepAction::ClickId {
            element_id,
            button,
            count,
            min_confidence,
        } => {
            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                Ok(t) => t,
                Err(e) => return StepExec::Failed(e),
            };
            *last_rev = Some(tree.rev);
            let Some(el) = tree.elements.iter().find(|e| e.id == *element_id) else {
                return StepExec::Failed(HostError::new(
                    "element_not_found",
                    format!("element id '{element_id}' not found"),
                ));
            };
            if let Some(min_c) = min_confidence
                && let Some(c) = el.effective_text_confidence()
                && c < *min_c
            {
                return StepExec::Pause {
                    reason: "low_confidence".to_string(),
                    candidates: vec![DecisionCandidate::from(el)],
                    tree,
                };
            }
            let [cx, cy] = el.center();
            match host
                .click_opt(console_idx, cx, cy, button, *count, humanize)
                .await
            {
                Ok(()) => StepExec::Done {
                    next_step: None,
                    detail: Some(json!({ "element_id": element_id, "x": cx, "y": cy })),
                },
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::ClickText {
            text,
            match_mode,
            ambiguity_policy,
            min_confidence,
            button,
            count,
            role,
        } => {
            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                Ok(t) => t,
                Err(e) => return StepExec::Failed(e),
            };
            *last_rev = Some(tree.rev);
            let matched = find_text_candidates(&tree.elements, text, *match_mode, role.as_deref());
            match resolve_candidate(matched, *ambiguity_policy, *min_confidence) {
                CandidateResolution::Selected(el) => {
                    let [cx, cy] = el.center();
                    match host
                        .click_opt(console_idx, cx, cy, button, *count, humanize)
                        .await
                    {
                        Ok(()) => StepExec::Done {
                            next_step: None,
                            detail: Some(json!({
                                "element_id": el.id,
                                "text": el.text,
                                "x": cx,
                                "y": cy,
                            })),
                        },
                        Err(e) => StepExec::Failed(e),
                    }
                }
                CandidateResolution::Pause { reason, candidates } => StepExec::Pause {
                    reason,
                    candidates,
                    tree,
                },
                CandidateResolution::Failed(err) => StepExec::Failed(err),
            }
        }

        StepAction::TypeInto {
            text,
            target_id,
            target_text,
            target_point,
            paste,
            key_delay_ms,
            ambiguity_policy,
            min_confidence,
        } => {
            if let Some([x, y]) = target_point {
                if let Err(e) = host
                    .click_opt(console_idx, *x, *y, "left", 1, humanize)
                    .await
                {
                    return StepExec::Failed(e);
                }
            } else if let Some(el_id) = target_id {
                let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                    Ok(t) => t,
                    Err(e) => return StepExec::Failed(e),
                };
                *last_rev = Some(tree.rev);
                let Some(el) = tree.elements.iter().find(|e| e.id == *el_id) else {
                    return StepExec::Failed(HostError::new(
                        "element_not_found",
                        format!("target_id '{el_id}' not found"),
                    ));
                };
                let [cx, cy] = el.center();
                if let Err(e) = host
                    .click_opt(console_idx, cx, cy, "left", 1, humanize)
                    .await
                {
                    return StepExec::Failed(e);
                }
            } else if let Some(t_text) = target_text {
                let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                    Ok(t) => t,
                    Err(e) => return StepExec::Failed(e),
                };
                *last_rev = Some(tree.rev);
                let matched =
                    find_text_candidates(&tree.elements, t_text, TextMatchMode::Contains, None);
                match resolve_candidate(matched, *ambiguity_policy, *min_confidence) {
                    CandidateResolution::Selected(el) => {
                        let [cx, cy] = el.center();
                        if let Err(e) = host
                            .click_opt(console_idx, cx, cy, "left", 1, humanize)
                            .await
                        {
                            return StepExec::Failed(e);
                        }
                    }
                    CandidateResolution::Pause { reason, candidates } => {
                        return StepExec::Pause {
                            reason,
                            candidates,
                            tree,
                        };
                    }
                    CandidateResolution::Failed(err) => return StepExec::Failed(err),
                }
            }

            match host
                .type_text_opt(console_idx, text, *paste, *key_delay_ms, humanize)
                .await
            {
                Ok(()) => StepExec::Done {
                    next_step: None,
                    detail: Some(json!({ "chars": text.chars().count(), "paste": paste })),
                },
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::Key {
            key,
            action,
            modifiers,
        } => match host
            .key_opt(console_idx, key, action, modifiers, humanize)
            .await
        {
            Ok(()) => StepExec::Done {
                next_step: None,
                detail: Some(json!({ "key": key, "action": action })),
            },
            Err(e) => StepExec::Failed(e),
        },

        StepAction::Scroll { x, y, dx, dy } => {
            match host
                .scroll_opt(console_idx, *x, *y, *dx, *dy, humanize)
                .await
            {
                Ok(()) => StepExec::Done {
                    next_step: None,
                    detail: Some(json!({ "x": x, "y": y, "dx": dx, "dy": dy })),
                },
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
            button,
            steps,
        } => match host
            .drag_opt(
                console_idx,
                *from_x,
                *from_y,
                *to_x,
                *to_y,
                button,
                *steps,
                humanize,
            )
            .await
        {
            Ok(()) => StepExec::Done {
                next_step: None,
                detail: Some(json!({
                    "from": [from_x, from_y],
                    "to": [to_x, to_y],
                    "steps": steps,
                })),
            },
            Err(e) => StepExec::Failed(e),
        },

        StepAction::ClipboardSet {
            text,
            image_png_base64,
        } => {
            let decoded_png = match image_png_base64 {
                Some(b64) => match decode_base64(b64, MAX_UPLOAD_BYTES) {
                    Ok(bytes) => Some(bytes),
                    Err(msg) => return StepExec::Failed(HostError::new("invalid_base64", msg)),
                },
                None => None,
            };
            match host
                .clipboard_set(text.as_deref(), decoded_png.as_deref())
                .await
            {
                Ok(()) => StepExec::Done {
                    next_step: None,
                    detail: Some(json!({
                        "has_text": text.is_some(),
                        "image_bytes": decoded_png.as_ref().map(|b| b.len()).unwrap_or(0),
                    })),
                },
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::ClipboardGet => match host.clipboard_get().await {
            Ok(cb) => StepExec::Done {
                next_step: None,
                detail: serde_json::to_value(cb).ok(),
            },
            Err(e) => StepExec::Failed(e),
        },

        StepAction::Upload {
            filename,
            data_base64,
        } => {
            let bytes = match decode_base64(data_base64, MAX_UPLOAD_BYTES) {
                Ok(b) => b,
                Err(msg) => return StepExec::Failed(HostError::new("invalid_base64", msg)),
            };
            match host.upload_file(filename, &bytes).await {
                Ok(res) => StepExec::Done {
                    next_step: None,
                    detail: serde_json::to_value(res).ok(),
                },
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::WaitChange {
            since_seq,
            timeout_ms,
            threshold_pixels,
        } => {
            let eff_timeout = (*timeout_ms).min(remaining_ms.max(1));
            match host
                .wait_change(console_idx, *since_seq, eff_timeout, *threshold_pixels)
                .await
            {
                Ok(res) if res.changed => StepExec::Done {
                    next_step: None,
                    detail: serde_json::to_value(res).ok(),
                },
                Ok(_) => StepExec::Failed(HostError::timeout(
                    "wait_change timed out without framebuffer change",
                )),
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::WaitStable {
            quiet_ms,
            timeout_ms,
            max_changed_ratio,
        } => {
            let eff_timeout = (*timeout_ms).min(remaining_ms.max(1));
            match host
                .wait_stable(console_idx, *quiet_ms, eff_timeout, *max_changed_ratio)
                .await
            {
                Ok(res) if res.stable => StepExec::Done {
                    next_step: None,
                    detail: serde_json::to_value(res).ok(),
                },
                Ok(_) => StepExec::Failed(HostError::timeout(
                    "wait_stable timed out before screen quiesced",
                )),
                Err(e) => StepExec::Failed(e),
            }
        }

        StepAction::WaitText {
            text,
            match_mode,
            timeout_ms,
            poll_ms,
            min_confidence,
        } => {
            let eff_timeout = (*timeout_ms).min(remaining_ms.max(1));
            let wait_deadline = Instant::now() + Duration::from_millis(eff_timeout);
            let poll = Duration::from_millis((*poll_ms).clamp(10, 500));
            loop {
                let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                    Ok(t) => t,
                    Err(e) => return StepExec::Failed(e),
                };
                *last_rev = Some(tree.rev);
                if let Some(el) = tree.elements.iter().find(|e| {
                    match_mode.matches(&e.text, text)
                        && confidence_ok(e.effective_text_confidence(), *min_confidence)
                }) {
                    return StepExec::Done {
                        next_step: None,
                        detail: Some(json!({
                            "element_id": el.id,
                            "text": el.text,
                            "rev": tree.rev,
                        })),
                    };
                }
                if Instant::now() >= wait_deadline {
                    return StepExec::Failed(HostError::timeout(format!(
                        "wait_text timed out waiting for '{text}'"
                    )));
                }
                let rem = wait_deadline.saturating_duration_since(Instant::now());
                tokio::time::sleep(poll.min(rem)).await;
            }
        }

        StepAction::FindTemplate {
            name,
            threshold_milli,
            max_matches,
            region,
            click_match,
            ambiguity_policy,
        } => {
            let matches = match host
                .find_template(
                    console_idx,
                    name,
                    *threshold_milli,
                    (*max_matches).clamp(1, 32),
                    *region,
                )
                .await
            {
                Ok(m) => m,
                Err(e) => return StepExec::Failed(e),
            };
            if matches.is_empty() {
                return StepExec::Failed(HostError::new(
                    "template_not_found",
                    format!("template '{name}' not matched above {threshold_milli}"),
                ));
            }
            if *click_match {
                if matches.len() > 1 {
                    match ambiguity_policy {
                        AmbiguityPolicy::Fail => {
                            return StepExec::Failed(HostError::new(
                                "ambiguous_template",
                                format!("template '{name}' matched {} locations", matches.len()),
                            ));
                        }
                        AmbiguityPolicy::NeedsDecision => {
                            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                                Ok(t) => t,
                                Err(e) => return StepExec::Failed(e),
                            };
                            *last_rev = Some(tree.rev);
                            let candidates: Vec<DecisionCandidate> = matches
                                .iter()
                                .enumerate()
                                .map(|(i, m)| DecisionCandidate {
                                    id: format!("tpl:{name}:{i}"),
                                    role: "template".to_string(),
                                    text: name.clone(),
                                    box_rect: [m.x, m.y, m.w, m.h],
                                    center: m.center(),
                                    ocr_conf: None,
                                    vis_conf: Some(m.score_milli),
                                    track_conf: None,
                                })
                                .collect();
                            return StepExec::Pause {
                                reason: "ambiguous_template".to_string(),
                                candidates,
                                tree,
                            };
                        }
                        AmbiguityPolicy::First => {}
                    }
                }
                let best = matches[0];
                let [cx, cy] = best.center();
                if let Err(e) = host
                    .click_opt(console_idx, cx, cy, "left", 1, humanize)
                    .await
                {
                    return StepExec::Failed(e);
                }
            }
            StepExec::Done {
                next_step: None,
                detail: serde_json::to_value(matches).ok(),
            }
        }

        StepAction::AssertText {
            text,
            match_mode,
            negate,
            min_confidence,
        } => {
            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                Ok(t) => t,
                Err(e) => return StepExec::Failed(e),
            };
            *last_rev = Some(tree.rev);
            let found = tree.elements.iter().any(|e| {
                match_mode.matches(&e.text, text)
                    && confidence_ok(e.effective_text_confidence(), *min_confidence)
            });
            let ok = if *negate { !found } else { found };
            if ok {
                StepExec::Done {
                    next_step: None,
                    detail: Some(json!({ "found": found, "negate": negate })),
                }
            } else {
                StepExec::Failed(HostError::new(
                    "assertion_failed",
                    format!("assert_text failed for '{text}' (found={found}, negate={negate})"),
                ))
            }
        }

        StepAction::AssertState { epoch, state_hash } => {
            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                Ok(t) => t,
                Err(e) => return StepExec::Failed(e),
            };
            *last_rev = Some(tree.rev);
            let epoch_ok = epoch.as_deref().is_none_or(|e| e == tree.epoch);
            let hash_ok = state_hash.as_deref().is_none_or(|h| h == tree.state_hash);
            if epoch_ok && hash_ok {
                StepExec::Done {
                    next_step: None,
                    detail: Some(json!({
                        "epoch": tree.epoch,
                        "state_hash": tree.state_hash,
                    })),
                }
            } else {
                StepExec::Failed(HostError::new(
                    "state_assertion_failed",
                    format!(
                        "state mismatch: got epoch={} state_hash={}",
                        tree.epoch, tree.state_hash
                    ),
                ))
            }
        }

        StepAction::Branch {
            condition,
            then_step,
            else_step,
        } => {
            let cond_met =
                match evaluate_branch_condition(host, console_idx, condition, last_rev).await {
                    Ok(v) => v,
                    Err(e) => return StepExec::Failed(e),
                };
            let next = if cond_met {
                Some(*then_step)
            } else {
                *else_step
            };
            StepExec::Done {
                next_step: next,
                detail: Some(json!({ "condition_met": cond_met, "next_step": next })),
            }
        }

        StepAction::Decide {
            reason,
            candidate_ids,
            role,
        } => {
            let tree = match host.ui_tree(console_idx, *last_rev, "active").await {
                Ok(t) => t,
                Err(e) => return StepExec::Failed(e),
            };
            *last_rev = Some(tree.rev);
            let candidates: Vec<DecisionCandidate> = tree
                .elements
                .iter()
                .filter(|el| {
                    let id_ok = candidate_ids.is_empty() || candidate_ids.contains(&el.id);
                    let role_ok = role
                        .as_deref()
                        .is_none_or(|r| el.role.eq_ignore_ascii_case(r));
                    id_ok && role_ok
                })
                .map(DecisionCandidate::from)
                .collect();
            StepExec::Pause {
                reason: reason.clone(),
                candidates,
                tree,
            }
        }
    }
}

async fn evaluate_branch_condition<H: AutomationHost + ?Sized>(
    host: &H,
    console_idx: u32,
    cond: &BranchCondition,
    last_rev: &mut Option<u64>,
) -> Result<bool, HostError> {
    match cond {
        BranchCondition::TextPresent {
            text,
            match_mode,
            min_confidence,
        } => {
            let tree = host.ui_tree(console_idx, *last_rev, "active").await?;
            *last_rev = Some(tree.rev);
            Ok(tree.elements.iter().any(|e| {
                match_mode.matches(&e.text, text)
                    && confidence_ok(e.effective_text_confidence(), *min_confidence)
            }))
        }
        BranchCondition::ElementPresent { element_id } => {
            let tree = host.ui_tree(console_idx, *last_rev, "active").await?;
            *last_rev = Some(tree.rev);
            Ok(tree.elements.iter().any(|e| e.id == *element_id))
        }
        BranchCondition::StateMatches { epoch, state_hash } => {
            let tree = host.ui_tree(console_idx, *last_rev, "active").await?;
            *last_rev = Some(tree.rev);
            let epoch_ok = epoch.as_deref().is_none_or(|e| e == tree.epoch);
            let hash_ok = state_hash.as_deref().is_none_or(|h| h == tree.state_hash);
            Ok(epoch_ok && hash_ok)
        }
        BranchCondition::TemplatePresent {
            name,
            threshold_milli,
        } => {
            let matches = host
                .find_template(console_idx, name, *threshold_milli, 1, None)
                .await?;
            Ok(!matches.is_empty())
        }
    }
}

// ---- Candidate selection & decision application ------------------------------------------------

enum CandidateResolution<'a> {
    Selected(&'a HostUiElement),
    Pause {
        reason: String,
        candidates: Vec<DecisionCandidate>,
    },
    Failed(HostError),
}

fn find_text_candidates<'a>(
    elements: &'a [HostUiElement],
    text: &str,
    mode: TextMatchMode,
    role: Option<&str>,
) -> Vec<&'a HostUiElement> {
    elements
        .iter()
        .filter(|el| {
            let role_ok = role.is_none_or(|r| el.role.eq_ignore_ascii_case(r));
            role_ok && mode.matches(&el.text, text)
        })
        .collect()
}

fn confidence_ok(observed: Option<u16>, min_conf: Option<u16>) -> bool {
    match (observed, min_conf) {
        (Some(c), Some(min_c)) => c >= min_c,
        (None, Some(_)) => false,
        (_, None) => true,
    }
}

fn resolve_candidate<'a>(
    mut matched: Vec<&'a HostUiElement>,
    policy: AmbiguityPolicy,
    min_confidence: Option<u16>,
) -> CandidateResolution<'a> {
    if matched.is_empty() {
        return CandidateResolution::Failed(HostError::new(
            "text_not_found",
            "no matching UI element found",
        ));
    }
    // Sort highest confidence first (stable tie-break by original order).
    matched.sort_by(|a, b| {
        b.effective_text_confidence()
            .unwrap_or(0)
            .cmp(&a.effective_text_confidence().unwrap_or(0))
    });

    if matched.len() > 1 {
        return match policy {
            AmbiguityPolicy::NeedsDecision => CandidateResolution::Pause {
                reason: "ambiguous_candidates".to_string(),
                candidates: matched.into_iter().map(DecisionCandidate::from).collect(),
            },
            AmbiguityPolicy::Fail => CandidateResolution::Failed(HostError::new(
                "ambiguous_candidates",
                format!("{} matching UI elements found", matched.len()),
            )),
            AmbiguityPolicy::First => {
                let top = matched[0];
                if !confidence_ok(top.effective_text_confidence(), min_confidence) {
                    CandidateResolution::Failed(HostError::new(
                        "low_confidence",
                        "top candidate below min_confidence",
                    ))
                } else {
                    CandidateResolution::Selected(top)
                }
            }
        };
    }

    let only = matched[0];
    if !confidence_ok(only.effective_text_confidence(), min_confidence) {
        return match policy {
            AmbiguityPolicy::NeedsDecision => CandidateResolution::Pause {
                reason: "low_confidence".to_string(),
                candidates: vec![DecisionCandidate::from(only)],
            },
            AmbiguityPolicy::Fail | AmbiguityPolicy::First => {
                CandidateResolution::Failed(HostError::new(
                    "low_confidence",
                    "candidate confidence below min_confidence",
                ))
            }
        };
    }

    CandidateResolution::Selected(only)
}

fn apply_choose_id(step: &mut PlanStep, element_id: String) {
    match &mut step.action {
        StepAction::ClickText { button, count, .. } => {
            step.action = StepAction::ClickId {
                element_id,
                button: button.clone(),
                count: *count,
                min_confidence: None,
            };
        }
        StepAction::ClickId {
            element_id: id,
            min_confidence,
            ..
        } => {
            *id = element_id;
            *min_confidence = None;
        }
        StepAction::TypeInto {
            target_id,
            target_text,
            target_point,
            min_confidence,
            ..
        } => {
            *target_id = Some(element_id);
            *target_text = None;
            *target_point = None;
            *min_confidence = None;
        }
        StepAction::Decide { .. } => {
            step.action = StepAction::ClickId {
                element_id,
                button: default_left(),
                count: 1,
                min_confidence: None,
            };
        }
        _ => {
            step.action = StepAction::ClickId {
                element_id,
                button: default_left(),
                count: 1,
                min_confidence: None,
            };
        }
    }
}

fn apply_choose_point(step: &mut PlanStep, x: i32, y: i32) {
    match &mut step.action {
        StepAction::ClickText { button, count, .. } | StepAction::ClickId { button, count, .. } => {
            step.action = StepAction::Click {
                x,
                y,
                button: button.clone(),
                count: *count,
            };
        }
        StepAction::TypeInto {
            target_id,
            target_text,
            target_point,
            min_confidence,
            ..
        } => {
            *target_id = None;
            *target_text = None;
            *target_point = Some([x, y]);
            *min_confidence = None;
        }
        _ => {
            step.action = StepAction::Click {
                x,
                y,
                button: default_left(),
                count: 1,
            };
        }
    }
}

// ---- Validation & utilities --------------------------------------------------------------------

fn validate_plan_request(req: &PlanRequest) -> Result<(), PlanApiError> {
    if req.steps.is_empty() {
        return Err(PlanApiError::bad_request(
            "empty_plan",
            "plan must contain at least 1 step",
        ));
    }
    if req.steps.len() > MAX_PLAN_STEPS {
        return Err(PlanApiError::bad_request(
            "too_many_steps",
            format!("plan exceeds MAX_PLAN_STEPS ({MAX_PLAN_STEPS})"),
        ));
    }
    if req.deadline_ms == 0 || req.deadline_ms > MAX_PLAN_DEADLINE_MS {
        return Err(PlanApiError::bad_request(
            "invalid_deadline",
            format!("deadline_ms must be in 1..={MAX_PLAN_DEADLINE_MS}"),
        ));
    }
    for step in &req.steps {
        validate_step(step, req.steps.len())?;
    }
    Ok(())
}

fn validate_step(step: &PlanStep, total_steps: usize) -> Result<(), PlanApiError> {
    if step.irreversible && matches!(step.on_fail, Some(OnFail::Jump { .. })) {
        return Err(PlanApiError::bad_request(
            "invalid_irreversible_fallback",
            "irreversible steps cannot use on_fail jump",
        ));
    }
    if let Some(OnFail::Jump { step: target }) = step.on_fail
        && target >= total_steps
    {
        return Err(PlanApiError::bad_request(
            "invalid_jump_target",
            format!("on_fail jump target {target} out of bounds ({total_steps})"),
        ));
    }
    match &step.action {
        StepAction::Branch {
            then_step,
            else_step,
            ..
        } => {
            if *then_step >= total_steps {
                return Err(PlanApiError::bad_request(
                    "invalid_branch_target",
                    format!("then_step {then_step} out of bounds ({total_steps})"),
                ));
            }
            if let Some(es) = else_step
                && *es >= total_steps
            {
                return Err(PlanApiError::bad_request(
                    "invalid_branch_target",
                    format!("else_step {es} out of bounds ({total_steps})"),
                ));
            }
        }
        StepAction::TypeInto { text, .. } => {
            if text.len() > MAX_STEP_TEXT_BYTES {
                return Err(PlanApiError::bad_request(
                    "text_too_large",
                    format!("type_into text exceeds {MAX_STEP_TEXT_BYTES} bytes"),
                ));
            }
        }
        StepAction::ClipboardSet {
            text,
            image_png_base64,
        } => {
            if text.is_none() && image_png_base64.is_none() {
                return Err(PlanApiError::bad_request(
                    "empty_clipboard_set",
                    "clipboard_set requires text or image_png_base64",
                ));
            }
            if let Some(t) = text
                && t.len() > MAX_STEP_TEXT_BYTES
            {
                return Err(PlanApiError::bad_request(
                    "text_too_large",
                    format!("clipboard_set text exceeds {MAX_STEP_TEXT_BYTES} bytes"),
                ));
            }
        }
        StepAction::Upload { filename, .. } => {
            if filename.trim().is_empty()
                || filename.contains('/')
                || filename.contains('\\')
                || filename.contains("..")
            {
                return Err(PlanApiError::bad_request(
                    "invalid_filename",
                    "upload filename must be a plain basename without path separators",
                ));
            }
        }
        StepAction::ClickText { text, .. }
        | StepAction::WaitText { text, .. }
        | StepAction::AssertText { text, .. }
            if text.is_empty() =>
        {
            return Err(PlanApiError::bad_request(
                "empty_text",
                "text query must not be empty",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn op_name(action: &StepAction) -> &'static str {
    match action {
        StepAction::Click { .. } => "click",
        StepAction::ClickId { .. } => "click_id",
        StepAction::ClickText { .. } => "click_text",
        StepAction::TypeInto { .. } => "type_into",
        StepAction::Key { .. } => "key",
        StepAction::Scroll { .. } => "scroll",
        StepAction::Drag { .. } => "drag",
        StepAction::ClipboardSet { .. } => "clipboard_set",
        StepAction::ClipboardGet => "clipboard_get",
        StepAction::Upload { .. } => "upload",
        StepAction::WaitChange { .. } => "wait_change",
        StepAction::WaitStable { .. } => "wait_stable",
        StepAction::WaitText { .. } => "wait_text",
        StepAction::FindTemplate { .. } => "find_template",
        StepAction::AssertText { .. } => "assert_text",
        StepAction::AssertState { .. } => "assert_state",
        StepAction::Branch { .. } => "branch",
        StepAction::Decide { .. } => "decide",
    }
}

async fn release_all_bounded<H: AutomationHost + ?Sized>(host: &H, console_idx: u32) {
    let _ = tokio::time::timeout(RELEASE_ALL_TIMEOUT, host.release_all(console_idx)).await;
}

fn bound_step_detail(detail: Option<Value>) -> Option<Value> {
    let val = detail?;
    let serialized_len = serde_json::to_vec(&val).map(|v| v.len()).unwrap_or(0);
    if serialized_len <= MAX_STEP_DETAIL_BYTES {
        Some(val)
    } else {
        Some(json!({
            "truncated": true,
            "original_bytes": serialized_len,
            "limit_bytes": MAX_STEP_DETAIL_BYTES,
        }))
    }
}

fn prune_expired(st: &mut EngineState, now: Instant) {
    let mut expired_exec_ids: HashSet<u64> = HashSet::new();
    st.paused.retain(|p| {
        if p.expires_at > now {
            true
        } else {
            expired_exec_ids.insert(p.exec_id);
            false
        }
    });
    let mut removed_bytes = 0usize;
    st.idempotency.retain(|c| {
        if c.expires_at > now {
            true
        } else {
            removed_bytes = removed_bytes.saturating_add(c.approx_bytes);
            false
        }
    });
    st.idempotency_bytes = st.idempotency_bytes.saturating_sub(removed_bytes);
    st.in_flight
        .retain(|f| f.expires_at > now && !expired_exec_ids.contains(&f.exec_id));
}

fn generate_resume_token() -> Result<String, PlanApiError> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw)
        .map_err(|e| PlanApiError::internal(format!("OS CSPRNG unavailable: {e}")))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Constant-time byte-slice equality (avoids early exit on first mismatching byte).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strict pure-Rust standard base64 decoder with upper output byte bound.
fn decode_base64(input: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if !cleaned.len().is_multiple_of(4) {
        return Err("base64 length must be a multiple of 4".to_string());
    }
    let estimated = (cleaned.len() / 4) * 3;
    if estimated > max_bytes.saturating_add(2) {
        return Err(format!("decoded payload exceeds limit ({max_bytes} bytes)"));
    }

    let mut out = Vec::with_capacity(estimated);
    let (chunks, _) = cleaned.as_chunks::<4>();
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let is_last = (chunk_idx + 1) * 4 == cleaned.len();
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if !is_last || i < 2 || (i == 2 && chunk[3] != b'=') {
                    return Err("invalid base64 padding".to_string());
                }
                pad += 1;
                vals[i] = 0;
            } else if pad > 0 {
                return Err("non-padding byte after '='".to_string());
            } else {
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err(format!("invalid base64 byte 0x{b:02x}")),
                };
            }
        }
        let n = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((n & 0xff) as u8);
        }
        if out.len() > max_bytes {
            return Err(format!("decoded payload exceeds limit ({max_bytes} bytes)"));
        }
    }
    Ok(out)
}

// ---- Unit tests --------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Debug, Default)]
    struct MockState {
        tree: Option<HostUiTree>,
        clicks: Vec<(u32, i32, i32, String, u8)>,
        typed: Vec<(u32, String, bool, u64)>,
        keys: Vec<(u32, String, String, Vec<String>)>,
        uploads: Vec<(String, Vec<u8>)>,
        clipboard_text: Option<String>,
        releases: Vec<u32>,
        fail_next_click: Option<HostError>,
        click_delay_ms: u64,
        template_matches: Vec<HostTemplateMatch>,
        vm_generation: u64,
    }

    struct MockHost {
        st: Mutex<MockState>,
    }

    impl MockHost {
        fn new(tree: HostUiTree) -> Self {
            Self {
                st: Mutex::new(MockState {
                    tree: Some(tree),
                    ..Default::default()
                }),
            }
        }

        fn set_tree(&self, tree: HostUiTree) {
            self.st.lock().unwrap().tree = Some(tree);
        }

        fn fail_next_click(&self, err: HostError) {
            self.st.lock().unwrap().fail_next_click = Some(err);
        }
    }

    impl AutomationHost for MockHost {
        fn vm_generation(&self) -> u64 {
            self.st.lock().unwrap().vm_generation
        }

        fn ui_tree<'a>(
            &'a self,
            _console_idx: u32,
            _since_rev: Option<u64>,
            _scope: &'a str,
        ) -> BoxFuture<'a, Result<HostUiTree, HostError>> {
            let tree = self.st.lock().unwrap().tree.clone();
            Box::pin(
                async move { tree.ok_or_else(|| HostError::new("no_frame", "no frame available")) },
            )
        }

        fn click<'a>(
            &'a self,
            console_idx: u32,
            x: i32,
            y: i32,
            button: &'a str,
            count: u8,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            let (err, delay_ms) = {
                let mut st = self.st.lock().unwrap();
                let err = st.fail_next_click.take();
                let delay = st.click_delay_ms;
                if err.is_none() && delay == 0 {
                    st.clicks
                        .push((console_idx, x, y, button.to_string(), count));
                }
                (err, delay)
            };
            if let Some(err) = err {
                return Box::pin(async move { Err(err) });
            }
            if delay_ms > 0 {
                let button = button.to_string();
                return Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    self.st
                        .lock()
                        .unwrap()
                        .clicks
                        .push((console_idx, x, y, button, count));
                    Ok(())
                });
            }
            Box::pin(async { Ok(()) })
        }

        fn move_mouse<'a>(
            &'a self,
            _console_idx: u32,
            _x: i32,
            _y: i32,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn drag<'a>(
            &'a self,
            _console_idx: u32,
            _from_x: i32,
            _from_y: i32,
            _to_x: i32,
            _to_y: i32,
            _button: &'a str,
            _steps: u16,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn scroll<'a>(
            &'a self,
            _console_idx: u32,
            _x: i32,
            _y: i32,
            _dx: i32,
            _dy: i32,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            Box::pin(async { Ok(()) })
        }

        fn key<'a>(
            &'a self,
            console_idx: u32,
            key: &'a str,
            action: &'a str,
            modifiers: &'a [String],
        ) -> BoxFuture<'a, Result<(), HostError>> {
            self.st.lock().unwrap().keys.push((
                console_idx,
                key.to_string(),
                action.to_string(),
                modifiers.to_vec(),
            ));
            Box::pin(async { Ok(()) })
        }

        fn type_text<'a>(
            &'a self,
            console_idx: u32,
            text: &'a str,
            paste: bool,
            key_delay_ms: u64,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            self.st.lock().unwrap().typed.push((
                console_idx,
                text.to_string(),
                paste,
                key_delay_ms,
            ));
            Box::pin(async { Ok(()) })
        }

        fn clipboard_set<'a>(
            &'a self,
            text: Option<&'a str>,
            _image_png: Option<&'a [u8]>,
        ) -> BoxFuture<'a, Result<(), HostError>> {
            self.st.lock().unwrap().clipboard_text = text.map(|s| s.to_string());
            Box::pin(async { Ok(()) })
        }

        fn clipboard_get<'a>(&'a self) -> BoxFuture<'a, Result<HostClipboard, HostError>> {
            let text = self.st.lock().unwrap().clipboard_text.clone();
            Box::pin(async move {
                Ok(HostClipboard {
                    text,
                    image_png_base64: None,
                    mime: Some("text/plain".to_string()),
                })
            })
        }

        fn upload_file<'a>(
            &'a self,
            filename: &'a str,
            bytes: &'a [u8],
        ) -> BoxFuture<'a, Result<HostUploadResult, HostError>> {
            self.st
                .lock()
                .unwrap()
                .uploads
                .push((filename.to_string(), bytes.to_vec()));
            let out = HostUploadResult {
                filename: filename.to_string(),
                bytes: bytes.len(),
                sha256: None,
            };
            Box::pin(async move { Ok(out) })
        }

        fn wait_change<'a>(
            &'a self,
            _console_idx: u32,
            _since_seq: Option<u64>,
            _timeout_ms: u64,
            _threshold_pixels: u32,
        ) -> BoxFuture<'a, Result<HostWaitChange, HostError>> {
            Box::pin(async {
                Ok(HostWaitChange {
                    changed: true,
                    frame_seq: 42,
                    changed_pixels: 512,
                    elapsed_ms: 8,
                })
            })
        }

        fn wait_stable<'a>(
            &'a self,
            _console_idx: u32,
            _quiet_ms: u64,
            _timeout_ms: u64,
            _max_changed_ratio: f32,
        ) -> BoxFuture<'a, Result<HostWaitStable, HostError>> {
            Box::pin(async {
                Ok(HostWaitStable {
                    stable: true,
                    frame_seq: 43,
                    changed_ratio: 0.0,
                    elapsed_ms: 60,
                })
            })
        }

        fn find_template<'a>(
            &'a self,
            _console_idx: u32,
            _name: &'a str,
            _threshold_milli: u16,
            _max_matches: usize,
            _region: Option<[i32; 4]>,
        ) -> BoxFuture<'a, Result<Vec<HostTemplateMatch>, HostError>> {
            let m = self.st.lock().unwrap().template_matches.clone();
            Box::pin(async move { Ok(m) })
        }

        fn release_all<'a>(&'a self, console_idx: u32) -> BoxFuture<'a, Result<(), HostError>> {
            self.st.lock().unwrap().releases.push(console_idx);
            Box::pin(async { Ok(()) })
        }
    }

    fn sample_tree(state_hash: &str, elements: Vec<HostUiElement>) -> HostUiTree {
        HostUiTree {
            epoch: "e1".to_string(),
            rev: 10,
            screen_hash: "scr_0001".to_string(),
            state_hash: state_hash.to_string(),
            elements,
            diff: json!({ "schema": "ui.1", "rev": 10 }),
        }
    }

    fn el(id: &str, role: &str, text: &str, box_rect: [i32; 4], ocr_conf: u16) -> HostUiElement {
        HostUiElement {
            id: id.to_string(),
            role: role.to_string(),
            text: text.to_string(),
            box_rect,
            flags: 1,
            known_flags: 1,
            ocr_conf: Some(ocr_conf),
            vis_conf: Some(980),
            track_conf: Some(990),
            parent: None,
        }
    }

    fn step(action: StepAction) -> PlanStep {
        PlanStep {
            id: None,
            console_idx: None,
            irreversible: false,
            on_fail: None,
            action,
        }
    }

    #[tokio::test]
    async fn happy_path_multi_step_plan() {
        let host = MockHost::new(sample_tree(
            "st_1",
            vec![
                el("k7m", "input", "Email", [100, 100, 200, 40], 980),
                el("q8n", "button", "Submit", [100, 200, 120, 40], 990),
            ],
        ));
        let engine = PlanEngine::new();
        let req = PlanRequest {
            expected_vm_generation: None,
            plan_id: Some("p-happy".to_string()),
            session_id: Some("sess-1".to_string()),
            idempotency_key: Some("idem-1".to_string()),
            console_idx: 0,
            deadline_ms: 5_000,
            humanize: None,
            steps: vec![
                step(StepAction::TypeInto {
                    text: "alice@example.com".to_string(),
                    target_id: Some("k7m".to_string()),
                    target_text: None,
                    target_point: None,
                    paste: true,
                    key_delay_ms: 5,
                    ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                    min_confidence: None,
                }),
                step(StepAction::Upload {
                    filename: "doc.txt".to_string(),
                    data_base64: "aGVsbG8=".to_string(), // "hello"
                }),
                step(StepAction::ClickText {
                    text: "Submit".to_string(),
                    match_mode: TextMatchMode::Exact,
                    ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                    min_confidence: Some(900),
                    button: "left".to_string(),
                    count: 1,
                    role: Some("button".to_string()),
                }),
                step(StepAction::WaitStable {
                    quiet_ms: 60,
                    timeout_ms: 1_000,
                    max_changed_ratio: 0.002,
                }),
            ],
        };

        let resp = engine.execute_plan(&host, req.clone()).await.unwrap();
        assert_eq!(resp.status, PlanStatus::Completed);
        assert_eq!(resp.completed_steps.len(), 4);
        assert_eq!(host.st.lock().unwrap().clicks.len(), 2);
        assert_eq!(host.st.lock().unwrap().typed.len(), 1);
        assert_eq!(host.st.lock().unwrap().uploads[0].1, b"hello");

        // Idempotency deduplication returns cached result without re-clicking.
        let resp2 = engine.execute_plan(&host, req).await.unwrap();
        assert_eq!(resp2.status, PlanStatus::Completed);
        assert_eq!(resp2.plan_id, "p-happy");
        assert_eq!(host.st.lock().unwrap().clicks.len(), 2);
    }

    #[tokio::test]
    async fn click_text_ambiguity_pauses_and_resumes_cleanly() {
        let host = MockHost::new(sample_tree(
            "st_ambig",
            vec![
                el("b1", "button", "Save", [100, 100, 80, 30], 950),
                el("b2", "button", "Save", [300, 100, 80, 30], 960),
            ],
        ));
        let engine = PlanEngine::new();
        let req = PlanRequest {
            expected_vm_generation: None,
            plan_id: None,
            session_id: Some("s1".to_string()),
            idempotency_key: None,
            console_idx: 0,
            deadline_ms: 5_000,
            humanize: None,
            steps: vec![
                step(StepAction::ClickText {
                    text: "Save".to_string(),
                    match_mode: TextMatchMode::Exact,
                    ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                    min_confidence: None,
                    button: "left".to_string(),
                    count: 1,
                    role: None,
                }),
                step(StepAction::Key {
                    key: "Return".to_string(),
                    action: "tap".to_string(),
                    modifiers: vec![],
                }),
            ],
        };

        let paused = engine.execute_plan(&host, req).await.unwrap();
        assert_eq!(paused.status, PlanStatus::NeedsDecision);
        assert_eq!(paused.reason.as_deref(), Some("ambiguous_candidates"));
        assert_eq!(paused.candidates.len(), 2);
        assert_eq!(host.st.lock().unwrap().clicks.len(), 0); // Paused BEFORE click!
        assert_eq!(host.st.lock().unwrap().releases, vec![0]);
        let token = paused.resume_token.clone().expect("resume_token present");
        assert_eq!(token.len(), 64);

        // Resume with chosen element ID.
        let resumed = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token.clone(),
                    session_id: Some("s1".to_string()),
                    decision: DecisionAction::ChooseId {
                        element_id: "b1".to_string(),
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(resumed.status, PlanStatus::Completed);
        assert_eq!(resumed.completed_steps.len(), 2);
        assert_eq!(host.st.lock().unwrap().clicks[0].1, 140); // center of [100,100,80,30]
        assert_eq!(host.st.lock().unwrap().keys.len(), 1);

        // Replaying the same single-use token must fail!
        let replay = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token,
                    session_id: Some("s1".to_string()),
                    decision: DecisionAction::Skip,
                },
            )
            .await;
        assert!(replay.is_err());
        assert_eq!(replay.unwrap_err().status_code, 409);
    }

    #[tokio::test]
    async fn resume_rejects_stale_state_hash_without_clicking() {
        let host = MockHost::new(sample_tree(
            "st_before",
            vec![
                el("b1", "button", "Delete", [10, 10, 60, 20], 980),
                el("b2", "button", "Delete", [100, 10, 60, 20], 980),
            ],
        ));
        let engine = PlanEngine::new();
        let paused = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClickText {
                        text: "Delete".to_string(),
                        match_mode: TextMatchMode::Exact,
                        ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                        min_confidence: None,
                        button: "left".to_string(),
                        count: 1,
                        role: None,
                    })],
                },
            )
            .await
            .unwrap();
        assert_eq!(paused.status, PlanStatus::NeedsDecision);
        let token = paused.resume_token.unwrap();

        // Screen mutates before resume arrives!
        host.set_tree(sample_tree("st_after_modal", vec![]));

        let res = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token,
                    session_id: None,
                    decision: DecisionAction::ChooseId {
                        element_id: "b1".to_string(),
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(res.status, PlanStatus::StateChanged);
        assert_eq!(res.state_hash.as_deref(), Some("st_after_modal"));
        assert_eq!(host.st.lock().unwrap().clicks.len(), 0);
    }

    #[tokio::test]
    async fn expired_resume_token_is_rejected() {
        let host = MockHost::new(sample_tree("st_exp", vec![]));
        let engine = PlanEngine::with_ttls(Duration::from_millis(20), Duration::from_secs(60));
        let paused = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::Decide {
                        reason: "confirm".to_string(),
                        candidate_ids: vec![],
                        role: None,
                    })],
                },
            )
            .await
            .unwrap();
        let token = paused.resume_token.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        let err = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token,
                    session_id: None,
                    decision: DecisionAction::Skip,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_resume_token");
    }

    #[tokio::test]
    async fn on_fail_jump_branch_executes_fallback() {
        let host = MockHost::new(sample_tree("st_fb", vec![]));
        let engine = PlanEngine::new();
        let mut s0 = step(StepAction::ClickId {
            element_id: "missing".to_string(),
            button: "left".to_string(),
            count: 1,
            min_confidence: None,
        });
        s0.on_fail = Some(OnFail::Jump { step: 2 });

        let req = PlanRequest {
            expected_vm_generation: None,
            plan_id: None,
            session_id: None,
            idempotency_key: None,
            console_idx: 0,
            deadline_ms: 5_000,
            humanize: None,
            steps: vec![
                s0,
                step(StepAction::Click {
                    x: 1,
                    y: 1,
                    button: "left".to_string(),
                    count: 1,
                }),
                step(StepAction::Click {
                    x: 99,
                    y: 88,
                    button: "left".to_string(),
                    count: 1,
                }),
            ],
        };

        let resp = engine.execute_plan(&host, req).await.unwrap();
        assert_eq!(resp.status, PlanStatus::Completed);
        assert_eq!(host.st.lock().unwrap().clicks.len(), 1);
        assert_eq!(host.st.lock().unwrap().clicks[0].1, 99);
    }

    #[tokio::test]
    async fn irreversible_timeout_returns_outcome_unknown_without_fallback() {
        let host = MockHost::new(sample_tree("st_irr", vec![]));
        host.fail_next_click(HostError::timeout("wire send timed out"));
        let engine = PlanEngine::new();

        let mut s0 = step(StepAction::Click {
            x: 50,
            y: 50,
            button: "left".to_string(),
            count: 1,
        });
        s0.irreversible = true;
        s0.on_fail = Some(OnFail::Continue);

        let resp = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![
                        s0,
                        step(StepAction::Click {
                            x: 200,
                            y: 200,
                            button: "left".to_string(),
                            count: 1,
                        }),
                    ],
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.status, PlanStatus::OutcomeUnknown);
        assert_eq!(resp.reason.as_deref(), Some("irreversible_timeout"));
        assert_eq!(host.st.lock().unwrap().clicks.len(), 0);
    }

    #[tokio::test]
    async fn bounds_enforced_max_steps_and_deadline() {
        let host = Arc::new(MockHost::new(sample_tree("st_b", vec![])));
        let engine = PlanEngine::new();

        // Too many steps
        let too_many = vec![step(StepAction::ClipboardGet); MAX_PLAN_STEPS + 1];
        let err = engine
            .execute_plan(
                host.as_ref(),
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 1_000,
                    humanize: None,
                    steps: too_many,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "too_many_steps");

        // Deadline out of bounds
        let err = engine
            .execute_plan(
                host.as_ref(),
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: MAX_PLAN_DEADLINE_MS + 1,
                    humanize: None,
                    steps: vec![step(StepAction::ClipboardGet)],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_deadline");

        // Infinite branch loop bounded by MAX_EXECUTED_ITERATIONS
        let loop_resp = engine
            .execute_plan(
                host.as_ref(),
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::Branch {
                        condition: BranchCondition::StateMatches {
                            epoch: Some("e1".to_string()),
                            state_hash: Some("st_b".to_string()),
                        },
                        then_step: 0,
                        else_step: None,
                    })],
                },
            )
            .await
            .unwrap();
        assert_eq!(loop_resp.status, PlanStatus::Failed);
        assert_eq!(loop_resp.reason.as_deref(), Some("max_iterations_exceeded"));
    }

    #[tokio::test]
    async fn session_binding_mismatch_and_abort_and_low_confidence() {
        let host = MockHost::new(sample_tree(
            "st_conf",
            vec![el("low1", "button", "Confirm", [20, 40, 100, 30], 700)],
        ));
        let engine = PlanEngine::new();
        let paused = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: Some("sess-A".to_string()),
                    idempotency_key: None,
                    console_idx: 2,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClickText {
                        text: "Confirm".to_string(),
                        match_mode: TextMatchMode::Exact,
                        ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                        min_confidence: Some(900),
                        button: "left".to_string(),
                        count: 1,
                        role: None,
                    })],
                },
            )
            .await
            .unwrap();
        assert_eq!(paused.status, PlanStatus::NeedsDecision);
        assert_eq!(paused.reason.as_deref(), Some("low_confidence"));
        let token = paused.resume_token.unwrap();

        // Wrong session_id must be rejected without consuming the token.
        let wrong = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token.clone(),
                    session_id: Some("sess-B".to_string()),
                    decision: DecisionAction::ChoosePoint { x: 70, y: 55 },
                },
            )
            .await
            .unwrap_err();
        assert_eq!(wrong.code, "invalid_resume_token");

        // Correct session_id succeeds with ChoosePoint and routes console_idx=2.
        let ok = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token,
                    session_id: Some("sess-A".to_string()),
                    decision: DecisionAction::ChoosePoint { x: 70, y: 55 },
                },
            )
            .await
            .unwrap();
        assert_eq!(ok.status, PlanStatus::Completed);
        assert_eq!(host.st.lock().unwrap().clicks[0].0, 2);
        assert_eq!(host.st.lock().unwrap().clicks[0].1, 70);
    }

    #[tokio::test]
    async fn paused_plan_capacity_evicts_oldest_lru() {
        let host = MockHost::new(sample_tree("st_lru", vec![]));
        let engine = PlanEngine::new();
        let mut tokens = Vec::new();
        for _ in 0..(MAX_ACTIVE_PAUSED_PLANS + 3) {
            let p = engine
                .execute_plan(
                    &host,
                    PlanRequest {
                        expected_vm_generation: None,
                        plan_id: None,
                        session_id: None,
                        idempotency_key: None,
                        console_idx: 0,
                        deadline_ms: 5_000,
                        humanize: None,
                        steps: vec![step(StepAction::Decide {
                            reason: "gate".to_string(),
                            candidate_ids: vec![],
                            role: None,
                        })],
                    },
                )
                .await
                .unwrap();
            tokens.push(p.resume_token.unwrap());
        }
        assert_eq!(engine.active_paused_count(), MAX_ACTIVE_PAUSED_PLANS);

        // Oldest token was evicted.
        let evicted = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: tokens[0].clone(),
                    session_id: None,
                    decision: DecisionAction::Abort,
                },
            )
            .await;
        assert!(evicted.is_err());

        // Newest token is still valid and aborts cleanly.
        let newest = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: tokens.last().unwrap().clone(),
                    session_id: None,
                    decision: DecisionAction::Abort,
                },
            )
            .await
            .unwrap();
        assert_eq!(newest.status, PlanStatus::Aborted);
    }

    #[test]
    fn base64_and_ct_eq_and_upload_filename_validation() {
        assert_eq!(decode_base64("aGVsbG8=", 64).unwrap(), b"hello");
        assert_eq!(decode_base64("YQ==", 64).unwrap(), b"a");
        assert_eq!(decode_base64("YWI=", 64).unwrap(), b"ab");
        assert!(decode_base64("abc", 64).is_err());
        assert!(decode_base64("aGVsbG8=", 3).is_err());
        assert!(ct_eq(b"abcdef", b"abcdef"));
        assert!(!ct_eq(b"abcdef", b"abcdeg"));
        assert!(!ct_eq(b"abc", b"abcd"));

        let bad_upload = PlanRequest {
            expected_vm_generation: None,
            plan_id: None,
            session_id: None,
            idempotency_key: None,
            console_idx: 0,
            deadline_ms: 1_000,
            humanize: None,
            steps: vec![step(StepAction::Upload {
                filename: "../etc/passwd".to_string(),
                data_base64: "YQ==".to_string(),
            })],
        };
        assert_eq!(
            validate_plan_request(&bad_upload).unwrap_err().code,
            "invalid_filename"
        );
    }

    #[tokio::test]
    async fn audit_hardening_irreversible_jump_stalled_host_override_console_and_inflight_idem() {
        let host = MockHost::new(sample_tree(
            "st_audit",
            vec![el("b1", "button", "Go", [10, 10, 50, 20], 990)],
        ));
        let engine = PlanEngine::new();

        // 1. Irreversible + OnFail::Jump rejected in validation.
        let mut bad_irr = step(StepAction::Click {
            x: 10,
            y: 10,
            button: "left".to_string(),
            count: 1,
        });
        bad_irr.irreversible = true;
        bad_irr.on_fail = Some(OnFail::Jump { step: 0 });
        let err = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 1_000,
                    humanize: None,
                    steps: vec![bad_irr],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_irreversible_fallback");

        // 2. Stalled host future hits remaining deadline -> OutcomeUnknown on irreversible step.
        host.st.lock().unwrap().click_delay_ms = 250;
        let mut slow_irr = step(StepAction::Click {
            x: 10,
            y: 10,
            button: "left".to_string(),
            count: 1,
        });
        slow_irr.irreversible = true;
        let stalled = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 30,
                    humanize: None,
                    steps: vec![slow_irr],
                },
            )
            .await
            .unwrap();
        assert_eq!(stalled.status, PlanStatus::OutcomeUnknown);
        host.st.lock().unwrap().click_delay_ms = 0;

        // 3. In-flight idempotency rejects duplicate while paused + OverrideStep console mismatch.
        let paused = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: Some("p-idem-pause".to_string()),
                    session_id: Some("s-idem".to_string()),
                    idempotency_key: Some("k-idem-1".to_string()),
                    console_idx: 1,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::Decide {
                        reason: "confirm".to_string(),
                        candidate_ids: vec![],
                        role: None,
                    })],
                },
            )
            .await
            .unwrap();
        assert_eq!(paused.status, PlanStatus::NeedsDecision);
        let token = paused.resume_token.unwrap();

        let dup = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: Some("s-idem".to_string()),
                    idempotency_key: Some("k-idem-1".to_string()),
                    console_idx: 1,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClipboardGet)],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(dup.status_code, 409);
        assert_eq!(dup.code, "idempotency_in_progress");

        // OverrideStep with mismatched console_idx must fail with 400 console_mismatch.
        let mut wrong_console_step = step(StepAction::ClipboardGet);
        wrong_console_step.console_idx = Some(9);
        let cm = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    expected_vm_generation: None,
                    resume_token: token,
                    session_id: Some("s-idem".to_string()),
                    decision: DecisionAction::OverrideStep {
                        step: Box::new(wrong_console_step),
                    },
                },
            )
            .await
            .unwrap_err();
        assert_eq!(cm.status_code, 400);
        assert_eq!(cm.code, "console_mismatch");
    }

    #[tokio::test]
    async fn irreversible_step_cannot_be_reexecuted_via_jump() {
        let host = MockHost::new(sample_tree("h1", vec![]));
        let engine = PlanEngine::new();

        let mut s0 = step(StepAction::Click {
            x: 100,
            y: 200,
            button: "left".to_string(),
            count: 1,
        });
        s0.irreversible = true;

        // Step 1 fails and jumps back to step 0 (irreversible!).
        let mut s1 = step(StepAction::AssertText {
            text: "NeverPresent".to_string(),
            match_mode: TextMatchMode::Exact,
            min_confidence: None,
            negate: false,
        });
        s1.on_fail = Some(OnFail::Jump { step: 0 });

        let resp = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: Some("p-irrev-jump".to_string()),
                    session_id: Some("s1".to_string()),
                    idempotency_key: None,
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![s0, s1],
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.status, PlanStatus::Failed);
        assert_eq!(resp.reason.as_deref(), Some("irreversible_repeat_blocked"));
        // Step 0 click must have fired AT MOST ONCE.
        assert_eq!(host.st.lock().unwrap().clicks.len(), 1);
    }

    #[tokio::test]
    async fn in_flight_idempotency_rejects_at_capacity_without_eviction() {
        let host = MockHost::new(sample_tree("h1", vec![]));
        let engine = PlanEngine::new();
        {
            let mut st = engine.state.lock().unwrap();
            let future = Instant::now() + Duration::from_secs(60);
            for i in 0..MAX_IDEMPOTENCY_ENTRIES {
                st.in_flight.push_back(InFlightIdempotency {
                    exec_id: i as u64 + 1,
                    session_id: "s-cap".to_string(),
                    key: format!("k-{i}"),
                    expires_at: future,
                });
            }
        }

        let err = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: None,
                    session_id: Some("s-cap".to_string()),
                    idempotency_key: Some("k-overflow".to_string()),
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClipboardGet)],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err.status_code, 429);
        assert_eq!(err.code, "idempotency_capacity_exceeded");
        assert_eq!(
            engine.state.lock().unwrap().in_flight.len(),
            MAX_IDEMPOTENCY_ENTRIES
        );
    }

    #[tokio::test]
    async fn oversized_step_detail_is_bounded_for_idempotency_cache() {
        let host = MockHost::new(sample_tree("h1", vec![]));
        host.st.lock().unwrap().clipboard_text = Some("A".repeat(MAX_STEP_DETAIL_BYTES * 3));
        let engine = PlanEngine::new();

        let resp = engine
            .execute_plan(
                &host,
                PlanRequest {
                    expected_vm_generation: None,
                    plan_id: Some("p-big-clip".to_string()),
                    session_id: Some("s-clip".to_string()),
                    idempotency_key: Some("k-big-clip".to_string()),
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClipboardGet)],
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.status, PlanStatus::Completed);
        let detail = resp.completed_steps[0].detail.as_ref().unwrap();
        assert_eq!(detail.get("truncated").and_then(Value::as_bool), Some(true));
        let st = engine.state.lock().unwrap();
        assert!(st.idempotency_bytes <= MAX_IDEMPOTENCY_CACHE_BYTES);
    }

    #[tokio::test]
    async fn vm_generation_mismatch_rejects_stale_plan_and_resume() {
        let host = MockHost::new(sample_tree(
            "h-gen",
            vec![
                el("b1", "button", "OK", [10, 10, 60, 30], 990),
                el("b2", "button", "OK", [90, 10, 60, 30], 990),
            ],
        ));
        host.st.lock().unwrap().vm_generation = 1;
        let engine = PlanEngine::new();

        // 1. Stale expected_vm_generation on execute_plan -> 409 Conflict
        let stale_exec = engine
            .execute_plan(
                &host,
                PlanRequest {
                    plan_id: None,
                    session_id: None,
                    idempotency_key: None,
                    expected_vm_generation: Some(99),
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClipboardGet)],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(stale_exec.status_code, 409);
        assert_eq!(stale_exec.code, "vm_generation_mismatch");

        // 2. Pause a plan at vm_generation=1, simulate Time Machine rollback -> gen=2,
        //    then resume_plan MUST fail with 409 even when expected_vm_generation is omitted (T2-09).
        let paused = engine
            .execute_plan(
                &host,
                PlanRequest {
                    plan_id: Some("p-gen".to_string()),
                    session_id: Some("s-gen".to_string()),
                    idempotency_key: None,
                    expected_vm_generation: Some(1),
                    console_idx: 0,
                    deadline_ms: 5_000,
                    humanize: None,
                    steps: vec![step(StepAction::ClickText {
                        text: "OK".to_string(),
                        role: None,
                        match_mode: TextMatchMode::Exact,
                        button: "left".to_string(),
                        count: 1,
                        ambiguity_policy: AmbiguityPolicy::NeedsDecision,
                        min_confidence: None,
                    })],
                },
            )
            .await
            .unwrap();
        assert_eq!(paused.status, PlanStatus::NeedsDecision);
        let token = paused.resume_token.unwrap();

        host.st.lock().unwrap().vm_generation = 2;
        let stale_resume = engine
            .resume_plan(
                &host,
                ResumePlanRequest {
                    resume_token: token,
                    session_id: Some("s-gen".to_string()),
                    expected_vm_generation: None,
                    decision: DecisionAction::ChooseId {
                        element_id: "b1".to_string(),
                    },
                },
            )
            .await
            .unwrap_err();
        assert_eq!(stale_resume.status_code, 409);
        assert_eq!(stale_resume.code, "vm_generation_mismatch");
    }
}
