#!/usr/bin/env python3
"""System-1 calibrated Decision-Model + selkies-qemu :9090 micro-plan reference loop.

Implements:
- Pluggable :class:`DecisionModel` protocol + zero-dep OpenAI-compatible HTTP adapter.
- AA-Symmetry neutral label permutation (decoupled from opaque element IDs).
- Tiered confidence gates (readonly >= 0.95, nav >= 0.99, form >= 0.995, irreversible gated).
- Text-first decisions with multimodal crop escalation ONLY when text confidence < threshold.
- Atomic ``resume_token`` handoff, bounded ``state_changed`` re-observation, and fail-closed
  ``outcome_unknown`` handling (never blind-retrying irreversible steps).
"""

from __future__ import annotations

import base64
import enum
import json
import math
import os
import random
import secrets
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Callable, Mapping, Protocol, Sequence

try:
    from .client import AutomationClient
except ImportError:
    from client import AutomationClient  # type: ignore[no-redef]


ABSTAIN_LABEL = "ABSTAIN"


class RiskTier(str, enum.Enum):
    """Calibrated confidence thresholds by action reversibility."""

    READONLY = "readonly"
    NAV = "nav"
    FORM = "form"
    IRREVERSIBLE = "irreversible"

    @property
    def threshold(self) -> float:
        return {
            RiskTier.READONLY: 0.95,
            RiskTier.NAV: 0.99,
            RiskTier.FORM: 0.995,
            RiskTier.IRREVERSIBLE: 0.999,
        }[self]


@dataclass(frozen=True)
class DecisionResult:
    """Single calibrated choice returned by a :class:`DecisionModel`."""

    choice: str
    confidence: float
    calibrated: bool = True
    rationale: str = ""


class DecisionModel(Protocol):
    """Pluggable external text or multimodal decision model interface."""

    def choose(
        self,
        prompt: str,
        options: Sequence[str],
        image_bytes: bytes | None = None,
        image_mime: str | None = None,
    ) -> DecisionResult: ...


class HttpDecisionModel:
    """Zero-dependency OpenAI-compatible ``/v1/chat/completions`` decision adapter."""

    def __init__(
        self,
        url: str,
        *,
        model: str = "decision-model",
        api_key: str | None = None,
        timeout: float = 15.0,
    ) -> None:
        if not url.startswith(("http://", "https://")):
            raise ValueError(f"DECISION_MODEL_URL must use http:// or https://: {url!r}")
        self._url = url
        self._model = model
        self._api_key = api_key or None
        self._timeout = float(timeout)

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> HttpDecisionModel:
        source = os.environ if env is None else env
        url = (source.get("DECISION_MODEL_URL") or "").strip()
        if not url:
            raise ValueError("DECISION_MODEL_URL is required")
        return cls(
            url,
            model=(source.get("DECISION_MODEL_NAME") or "decision-model").strip(),
            api_key=(source.get("DECISION_MODEL_API_KEY") or "").strip() or None,
            timeout=float((source.get("DECISION_MODEL_TIMEOUT") or "15").strip()),
        )

    def choose(
        self,
        prompt: str,
        options: Sequence[str],
        image_bytes: bytes | None = None,
        image_mime: str | None = None,
    ) -> DecisionResult:
        system_msg = (
            "You are a calibrated UI decision model. Choose exactly one option from the allowed "
            "list or ABSTAIN. Respond with strict JSON only: "
            '{"choice":"<OPTION>","confidence":0.0,"calibrated":true,"rationale":"short"}.'
        )
        user_text = f"{prompt}\nAllowed choices: {json.dumps(list(options))}"
        if image_bytes is not None:
            mime = image_mime or "image/jpeg"
            b64 = base64.b64encode(image_bytes).decode("ascii")
            user_content: Any = [
                {"type": "text", "text": user_text},
                {"type": "image_url", "image_url": {"url": f"data:{mime};base64,{b64}"}},
            ]
        else:
            user_content = user_text

        body = json.dumps(
            {
                "model": self._model,
                "temperature": 0.0,
                "response_format": {"type": "json_object"},
                "messages": [
                    {"role": "system", "content": system_msg},
                    {"role": "user", "content": user_content},
                ],
            },
            separators=(",", ":"),
        ).encode("utf-8")

        headers = {"Content-Type": "application/json"}
        if self._api_key:
            headers["Authorization"] = f"Bearer {self._api_key}"

        req = urllib.request.Request(self._url, data=body, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                raw = json.loads(resp.read().decode("utf-8"))
        except (urllib.error.URLError, OSError, json.JSONDecodeError) as exc:
            return DecisionResult(
                choice=ABSTAIN_LABEL,
                confidence=0.0,
                calibrated=False,
                rationale=f"model transport/parse failure: {exc}",
            )

        try:
            content = raw["choices"][0]["message"]["content"]
            parsed = json.loads(content) if isinstance(content, str) else content
            if not isinstance(parsed, dict):
                raise TypeError("model reply is not a JSON object")
            choice = str(parsed["choice"])
            raw_conf = parsed["confidence"]
            if isinstance(raw_conf, bool):
                raise TypeError("confidence must be numeric")
            conf = float(raw_conf)
            if not math.isfinite(conf):
                return DecisionResult(
                    choice=ABSTAIN_LABEL,
                    confidence=0.0,
                    calibrated=False,
                    rationale="non-finite confidence",
                )
            raw_cal = parsed.get("calibrated")
            calibrated = raw_cal if isinstance(raw_cal, bool) else False
            rationale = str(parsed.get("rationale", ""))
        except (KeyError, IndexError, TypeError, ValueError, json.JSONDecodeError) as exc:
            return DecisionResult(
                choice=ABSTAIN_LABEL,
                confidence=0.0,
                calibrated=False,
                rationale=f"malformed model reply: {exc}",
            )

        if choice not in options:
            return DecisionResult(
                choice=ABSTAIN_LABEL,
                confidence=0.0,
                calibrated=False,
                rationale=f"choice {choice!r} not in allowed options",
            )
        return DecisionResult(
            choice=choice,
            confidence=max(0.0, min(1.0, conf)),
            calibrated=calibrated,
            rationale=rationale,
        )


def _neutral_label(index: int) -> str:
    """Map ``0 -> 'A'``, ``25 -> 'Z'``, ``26 -> 'AA'``, etc."""
    out = ""
    n = index
    while True:
        out = chr(ord("A") + (n % 26)) + out
        n = (n // 26) - 1
        if n < 0:
            return out


def build_aa_symmetry_prompt(
    goal: str,
    reason: str,
    candidates: Sequence[Mapping[str, Any]],
    *,
    rng: random.Random | None = None,
    fixed_label_map: Sequence[tuple[str, str]] | None = None,
) -> tuple[str, list[str], dict[str, str]]:
    """Build an AA-Symmetry neutral-labeled prompt decoupled from opaque element IDs.

    Returns ``(prompt, allowed_options, label_to_element_id)``.
    """
    by_id = {str(c["id"]): c for c in candidates if "id" in c}
    label_to_id: dict[str, str] = {}
    lines: list[str] = [f"Goal: {goal}", f"Decision reason: {reason}", "Candidates:"]

    if fixed_label_map:
        ordered_pairs = [(lbl, eid) for lbl, eid in fixed_label_map if eid in by_id]
    else:
        ids = [str(c["id"]) for c in candidates if "id" in c]
        shuffled = list(ids)
        shuffler = rng if rng is not None else secrets.SystemRandom()
        shuffler.shuffle(shuffled)
        ordered_pairs = [(_neutral_label(i), eid) for i, eid in enumerate(shuffled)]

    options: list[str] = []
    for label, eid in ordered_pairs:
        cand = by_id[eid]
        label_to_id[label] = eid
        options.append(label)
        role = cand.get("role", "element")
        text = cand.get("text", "")
        box = cand.get("box", [])
        lines.append(f"  [{label}] role={role!r} text={text!r} box={box}")

    options.append(ABSTAIN_LABEL)
    lines.append(f"  [{ABSTAIN_LABEL}] Decline if ambiguous or unsafe.")
    return "\n".join(lines), options, label_to_id


@dataclass
class LoopOutcome:
    """Final audit record returned by :func:`run_plan_with_decisions`."""

    status: str
    response: dict[str, Any]
    decisions_made: int = 0
    crop_escalations: int = 0
    state_retries: int = 0
    history: list[dict[str, Any]] = field(default_factory=list)


def _passes_gate(
    result: DecisionResult,
    tier: RiskTier,
    *,
    allow_irreversible: bool,
    confirm_irreversible: Callable[[str, Mapping[str, Any]], bool] | None,
    chosen_candidate: Mapping[str, Any] | None,
) -> bool:
    if (
        not result.calibrated
        or result.choice == ABSTAIN_LABEL
        or not math.isfinite(result.confidence)
    ):
        return False
    if result.confidence < tier.threshold:
        return False
    if tier == RiskTier.IRREVERSIBLE:
        if not allow_irreversible:
            return False
        if confirm_irreversible is not None and chosen_candidate is not None:
            return bool(confirm_irreversible(result.choice, chosen_candidate))
    return True


def run_plan_with_decisions(
    client: AutomationClient,
    model: DecisionModel,
    *,
    goal: str,
    steps: Sequence[Mapping[str, Any]],
    risk_tier: RiskTier = RiskTier.NAV,
    session_id: str | None = None,
    plan_id: str | None = None,
    console_idx: int = 0,
    deadline_ms: int = 15000,
    max_decisions: int = 8,
    max_state_retries: int = 2,
    allow_irreversible: bool = False,
    confirm_irreversible: Callable[[str, Mapping[str, Any]], bool] | None = None,
    replan_fn: Callable[[dict[str, Any], dict[str, Any]], Sequence[Mapping[str, Any]] | None] | None = None,
    rng: random.Random | None = None,
) -> LoopOutcome:
    """Execute a bounded micro-plan with calibrated text-first + multimodal crop decisioning."""
    active_session = session_id or f"decision-{secrets.token_hex(6)}"
    current_steps: Sequence[Mapping[str, Any]] = list(steps)
    decisions_made = 0
    crop_escalations = 0
    state_retries = 0
    history: list[dict[str, Any]] = []

    def _has_irreversible(plan_steps: Sequence[Mapping[str, Any]]) -> bool:
        return any(bool(s.get("irreversible")) for s in plan_steps)

    response = client.plan(
        current_steps,
        plan_id=plan_id,
        session_id=active_session,
        idempotency_key=f"plan-{secrets.token_hex(8)}",
        console_idx=console_idx,
        deadline_ms=deadline_ms,
    )

    while True:
        status = str(response.get("status", ""))
        history.append({"event": "plan_response", "status": status, "step": response.get("step")})

        if status == "completed":
            return LoopOutcome(
                status="completed",
                response=response,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        # Fail-closed immediately on irreversible timeout: NEVER blind-retry.
        if status == "outcome_unknown":
            return LoopOutcome(
                status="outcome_unknown",
                response=response,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        if status == "state_changed":
            if state_retries >= max_state_retries or _has_irreversible(current_steps):
                return LoopOutcome(
                    status="state_changed",
                    response=response,
                    decisions_made=decisions_made,
                    crop_escalations=crop_escalations,
                    state_retries=state_retries,
                    history=history,
                )
            state_retries += 1
            tree = client.ui_tree(scope="active", console_idx=console_idx)
            history.append({"event": "reobserve", "rev": tree.get("rev")})
            if replan_fn is not None:
                next_steps = replan_fn(tree, response)
                if not next_steps:
                    return LoopOutcome(
                        status="state_changed",
                        response=response,
                        decisions_made=decisions_made,
                        crop_escalations=crop_escalations,
                        state_retries=state_retries,
                        history=history,
                    )
                current_steps = list(next_steps)
            response = client.plan(
                current_steps,
                plan_id=plan_id,
                session_id=active_session,
                idempotency_key=f"retry-{state_retries}-{secrets.token_hex(8)}",
                console_idx=console_idx,
                deadline_ms=deadline_ms,
            )
            continue

        if status != "needs_decision":
            return LoopOutcome(
                status=status or "failed",
                response=response,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        if decisions_made >= max_decisions:
            token = response.get("resume_token")
            if isinstance(token, str) and token:
                try:
                    client.plan_resume(token, {"action": "abort"}, session_id=active_session)
                except Exception:
                    pass
            return LoopOutcome(
                status="decision_limit_exceeded",
                response=response,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        decisions_made += 1
        resume_token = str(response.get("resume_token") or "")
        candidates = list(response.get("candidates") or [])
        reason = str(response.get("reason") or "ambiguous step")
        by_id = {str(c["id"]): c for c in candidates if "id" in c}

        if not resume_token or not candidates:
            return LoopOutcome(
                status="abstained",
                response=response,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        # Stage 1: Text-only AA-Symmetry decision (zero pixels transferred).
        prompt, options, label_to_id = build_aa_symmetry_prompt(
            goal, reason, candidates, rng=rng
        )
        decision = model.choose(prompt, options, image_bytes=None, image_mime=None)
        chosen_id = label_to_id.get(decision.choice)
        accepted = _passes_gate(
            decision,
            risk_tier,
            allow_irreversible=allow_irreversible,
            confirm_irreversible=confirm_irreversible,
            chosen_candidate=by_id.get(chosen_id) if chosen_id else None,
        )
        history.append(
            {
                "event": "text_decision",
                "choice": decision.choice,
                "confidence": decision.confidence,
                "calibrated": decision.calibrated,
                "accepted": accepted,
            }
        )

        # Stage 2: Multimodal crop escalation ONLY when the text decision was calibrated,
        # not an explicit abstain, and simply fell below the tier confidence threshold
        # (and the irreversible gate is not closed).
        can_escalate_crop = (
            not accepted
            and decision.calibrated
            and decision.choice != ABSTAIN_LABEL
            and math.isfinite(decision.confidence)
            and decision.confidence < risk_tier.threshold
            and not (risk_tier == RiskTier.IRREVERSIBLE and not allow_irreversible)
            and response.get("epoch") is not None
            and response.get("rev") is not None
        )
        if can_escalate_crop:
            crop_escalations += 1
            crop = client.ui_tree_crop(
                epoch=str(response["epoch"]),
                rev=int(response["rev"]),
                ids=[str(c["id"]) for c in candidates if "id" in c],
                pad=32,
                max_edge=1024,
                annotate=True,
                neutral_labels=True,
                fmt="jpeg",
                quality=80,
                console_idx=console_idx,
            )
            if not crop.label_map:
                history.append({"event": "crop_missing_label_map"})
                chosen_id = None
                accepted = False
            else:
                crop_prompt, crop_options, crop_label_to_id = build_aa_symmetry_prompt(
                    goal,
                    reason,
                    candidates,
                    fixed_label_map=crop.label_map,
                    rng=rng,
                )
                decision = model.choose(
                    crop_prompt,
                    crop_options,
                    image_bytes=crop.data,
                    image_mime=crop.content_type,
                )
                label_to_id = crop_label_to_id
                chosen_id = label_to_id.get(decision.choice)
                accepted = _passes_gate(
                    decision,
                    risk_tier,
                    allow_irreversible=allow_irreversible,
                    confirm_irreversible=confirm_irreversible,
                    chosen_candidate=by_id.get(chosen_id) if chosen_id else None,
                )
                history.append(
                    {
                        "event": "crop_decision",
                        "choice": decision.choice,
                        "confidence": decision.confidence,
                        "calibrated": decision.calibrated,
                        "accepted": accepted,
                        "crop_bytes": len(crop.data),
                    }
                )

        if not accepted or not chosen_id:
            try:
                abort_resp = client.plan_resume(
                    resume_token, {"action": "abort"}, session_id=active_session
                )
            except Exception:
                abort_resp = response
            return LoopOutcome(
                status="abstained",
                response=abort_resp,
                decisions_made=decisions_made,
                crop_escalations=crop_escalations,
                state_retries=state_retries,
                history=history,
            )

        response = client.plan_resume(
            resume_token,
            {"action": "choose_id", "element_id": chosen_id},
            session_id=active_session,
        )
