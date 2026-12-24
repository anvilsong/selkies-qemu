"""Zero-dependency MCP server and Decision-Model client for selkies-qemu's :9090 API."""

from .client import AutomationClient, AutomationError, ImageCapture
from .decision_loop import (
    DecisionModel,
    DecisionResult,
    HttpDecisionModel,
    LoopOutcome,
    RiskTier,
    run_plan_with_decisions,
)
from .selkies_mcp import McpServer

__all__ = [
    "AutomationClient",
    "AutomationError",
    "DecisionModel",
    "DecisionResult",
    "HttpDecisionModel",
    "ImageCapture",
    "LoopOutcome",
    "McpServer",
    "RiskTier",
    "run_plan_with_decisions",
]
