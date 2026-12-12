# SPDX-License-Identifier: Apache-2.0
"""MemHouse for Pydantic AI (the package `pydantic-ai-slim`, or `pydantic-ai`).

    from pydantic_ai import Agent
    from memhouse import MemHouse
    from memhouse.adapters.pydantic_ai import MemHouseMemory

    memory = MemHouseMemory(MemHouse(), "customer:acme", session_id="ticket-8812")
    agent = Agent("<model>", instructions="...", capabilities=[memory])
    result = await agent.run("When does Acme renew?")
    await memory.end_session()

`MemHouseMemory` is the memory of one conversation about one subject, as a Pydantic AI
capability. Give it to the agent, or to one run (`agent.run(..., capabilities=[memory])`) when
the agent serves many conversations:

| Part | Form in Pydantic AI | API call |
|---|---|---|
| `toolset` (given by the capability) | a `FunctionToolset` with `remember`, `recall`, `revise`, `forget` | the operation of the same name |
| `before_model_request` | capability hook | `recall`, added to the instructions of that request |
| `after_run` | capability hook | `ingest` of the turn |
| `after_tool_execute` | capability hook | `remember` of a tool's result |
| `end_session()` | called by you: the framework has no such event | `ingest` of buffered turns |

It is wiring only. Every part calls the SDK client or `MemoryHooks` and nothing is decided
here: what is stored, held, quarantined or returned is decided by the MemHouse engine (INT-03).

There is no message-history store. A run's `message_history` must come back exactly as the
framework wrote it, tool calls and all; MemHouse stores turns as governed memory (screened,
deduplicated, possibly quarantined), which is not that. Keep the messages where you keep them
now and use this for memory.

Needs `pydantic-ai-slim` (Python 3.11 or newer): install `memhouse[pydantic-ai]`.
"""

from __future__ import annotations

import asyncio
from dataclasses import replace
from typing import Any, Collection, Dict, Optional, Union

try:
    from pydantic_ai import AgentRunResult, FunctionToolset, ModelRetry, RunContext
    from pydantic_ai.capabilities import AbstractCapability
    from pydantic_ai.messages import InstructionPart, ModelRequest, TextContent, ToolCallPart, UserPromptPart
    from pydantic_ai.models import ModelRequestContext
    from pydantic_ai.tools import ToolDefinition
    from pydantic_core import to_json
except ImportError as e:  # the framework is an optional extra
    raise ImportError("memhouse.adapters.pydantic_ai needs Pydantic AI (Python 3.11 or newer): install `memhouse[pydantic-ai]`") from e

from .._generated import IngestResult, MemoryKind
from ..client import MemHouse, MemHouseError
from ..hooks import MemoryHooks
from . import _tools


def memory_toolset(client: MemHouse, subject: str, *, wait: bool = False) -> FunctionToolset[Any]:
    """The memory tools `remember`, `recall`, `revise` and `forget`, bound to `subject`, as a
    toolset (`Agent(..., toolsets=[...])`).

    Each is one API call and returns the API's answer. `wait` asks the API for the write gate's
    decision in the answer of `remember` and `revise`, so the model sees whether a memory was
    stored or held. An error answer of the API (an unknown id, say) reaches the model as the
    framework's retry message, with the API's error code and message; any other failure is
    raised, as the framework does for a tool that fails.
    """

    def remember(content: str, kind: Optional[MemoryKind] = None) -> Dict[str, Any]:
        with _api_errors():
            return dict(client.remember(_tools.remember_request(subject, content, kind, wait)))

    def recall(query: str, k: Optional[int] = None) -> Dict[str, Any]:
        with _api_errors():
            return dict(client.recall(_tools.recall_request(subject, query, k)))

    def revise(id: str, content: str) -> Dict[str, Any]:
        with _api_errors():
            return dict(client.revise(_tools.revise_request(id, content, wait)))

    def forget(id: str) -> Dict[str, Any]:
        with _api_errors():
            return dict(client.forget(_tools.forget_request(id)))

    remember.__doc__, recall.__doc__, revise.__doc__, forget.__doc__ = _tools.REMEMBER_DOC, _tools.RECALL_DOC, _tools.REVISE_DOC, _tools.FORGET_DOC
    # The functions are synchronous (the client is): the framework runs them in a worker thread.
    return FunctionToolset([remember, recall, revise, forget], docstring_format="google")


class _api_errors:
    """An error answer of the API is meant for the caller, so the model gets it: as a
    `ModelRetry`, the framework's way to tell the model that a tool call did not work."""

    def __enter__(self) -> None:
        return None

    def __exit__(self, kind: Any, error: Any, traceback: Any) -> None:
        if isinstance(error, MemHouseError) and error.code != "transport":
            raise ModelRetry(f"MemHouse answered {error.code}: {error.error}") from error


class MemHouseMemory(AbstractCapability[Any]):
    """MemHouse for one conversation (`session_id`) of an agent about one `subject`, as a
    capability: `Agent(..., capabilities=[memory])` or `agent.run(..., capabilities=[memory])`.

    - `wait`, `source`, `buffer_turns`: as for `MemoryHooks`; `wait` also applies to the tools.
    - `recall_options`: further fields of the recall made before each model request (`k`,
      `kinds`, `token_budget`, `render_format`, ...).
    - `tool_results`: which tools' results are proposed as memory when they return: `True` for
      every tool but the memory tools themselves (their results are already memory), `False`
      for none, or the names of the tools.

    `hooks` is the `MemoryHooks` behind it; `hooks.last_recall` is the latest recall's whole
    answer and `last_turn` the API's answer to the latest proposed turn. `toolset` is the
    memory tools, which the capability gives to the agent.
    """

    def __init__(
        self,
        client: MemHouse,
        subject: str,
        session_id: Optional[str] = None,
        *,
        wait: bool = False,
        source: Optional[str] = None,
        buffer_turns: bool = False,
        recall_options: Optional[Dict[str, Any]] = None,
        tool_results: Union[bool, Collection[str]] = True,
    ) -> None:
        self.hooks = MemoryHooks(client, subject, session_id, buffer_turns=buffer_turns, wait=wait, source=source)
        self.toolset: FunctionToolset[Any] = memory_toolset(client, subject, wait=wait)
        self.recall_options: Dict[str, Any] = dict(recall_options or {})
        self.tool_results = tool_results
        self.last_turn: Optional[IngestResult] = None

    def get_toolset(self) -> FunctionToolset[Any]:
        return self.toolset

    async def before_model_request(self, ctx: RunContext[Any], request_context: ModelRequestContext) -> ModelRequestContext:
        """Recall for the latest user message and add the rendered memories to the instructions
        of this model request. The messages are left as they are; with nothing recalled, so
        are the instructions."""
        query = _last_user_text(ctx)
        if not query:
            return request_context
        block = await asyncio.to_thread(self.hooks.before_model_call, query, **self.recall_options)
        if not block:
            return request_context
        # The instruction parts are what the model receives; changed here, for this request only.
        parameters = request_context.model_request_parameters
        parts = [*(parameters.instruction_parts or []), InstructionPart(content=block, dynamic=True)]
        return replace(request_context, model_request_parameters=replace(parameters, instruction_parts=parts))

    async def after_tool_execute(self, ctx: RunContext[Any], *, call: ToolCallPart, tool_def: ToolDefinition, args: Any, result: Any) -> Any:
        if self._wants_result_of(call.tool_name):
            await asyncio.to_thread(self.hooks.on_tool_result, call.tool_name, _text(result))
        return result

    async def after_run(self, ctx: RunContext[Any], *, result: AgentRunResult[Any]) -> AgentRunResult[Any]:
        # The turn is the run's latest user message and its output. Without both there is no
        # round to propose (a run that only compacts the history has no output).
        user = _last_user_text(ctx)
        if user and result.output is not None:
            self.last_turn = await asyncio.to_thread(self.hooks.after_turn, user, _text(result.output))
        return result

    async def end_session(self) -> Optional[IngestResult]:
        """The end of the conversation: `MemoryHooks.at_session_end` (sends buffered turns)."""
        return await asyncio.to_thread(self.hooks.at_session_end)

    def _wants_result_of(self, tool_name: str) -> bool:
        if isinstance(self.tool_results, bool):
            return self.tool_results and tool_name not in _tools.TOOL_NAMES
        return tool_name in self.tool_results


def _text(value: Any) -> str:
    """Text as it is, anything else as compact JSON: an output or a tool result may be a model
    or a dataclass, which the framework's own serializer writes."""
    return value if isinstance(value, str) else to_json(value, fallback=str).decode()


def _content_text(content: Any) -> str:
    """The text of a user prompt: a string, or a sequence of which the text items count."""
    if isinstance(content, str):
        return content
    return "".join(item if isinstance(item, str) else item.content for item in content or () if isinstance(item, (str, TextContent)))


def _last_user_text(ctx: RunContext[Any]) -> str:
    """The text of the run's user prompt or, in a run that has none (it continues a message
    history), of the latest user prompt among its messages."""
    if ctx.prompt is not None:
        return _content_text(ctx.prompt)
    for message in reversed(ctx.messages):
        if isinstance(message, ModelRequest):
            for part in reversed(message.parts):
                if isinstance(part, UserPromptPart):
                    return _content_text(part.content)
    return ""


__all__ = ["MemHouseMemory", "memory_toolset"]
