# SPDX-License-Identifier: Apache-2.0
"""MemHouse for LlamaIndex (the package `llama-index-core`).

    from llama_index.core.agent.workflow import FunctionAgent
    from memhouse import MemHouse
    from memhouse.adapters.llamaindex import MemHouseMemory

    memory = MemHouseMemory.from_client(MemHouse(), "customer:acme", session_id="ticket-8812")
    agent = FunctionAgent(llm=llm, system_prompt="...", tools=memory.tools)
    response = await agent.run(user_msg="When does Acme renew?", memory=memory)

| Part | Form in LlamaIndex | API call |
|---|---|---|
| `memory_tools`, `MemHouseMemory.tools` | `FunctionTool`s `remember`, `recall`, `revise`, `forget` | the operation of the same name |
| `MemHouseMemoryBlock` | a `BaseMemoryBlock` for a `Memory`: read before a model call | `recall`; the rendered memories go to the prompt |
| `MemHouseMemoryBlock`, in a `Memory` of your own | messages that leave its short-term history are put to the block | `ingest` of each round among them |
| `MemHouseMemory` | a `Memory` with the block: the chat history as the framework keeps it, and each finished round and tool result proposed when it is put | `ingest` of the round, `remember` of a tool result |

It is wiring only. Every part calls the SDK client or `MemoryHooks` and nothing is decided
here: what is stored, held, quarantined or returned is decided by the MemHouse engine (INT-03).

MemHouse is not the chat history. A `Memory` must give back the conversation's messages exactly
as they were put, in order, and replace or drop them on request; MemHouse stores turns as
governed memory (screened, deduplicated, possibly quarantined), which is not that. So
`MemHouseMemory` keeps the history where `Memory` keeps it (its chat store), and `set` and
`reset` change that history only: nothing is written to or deleted from MemHouse by them.

Needs `llama-index-core` (Python 3.11 or newer): install `memhouse[llamaindex]`.
"""

from __future__ import annotations

import asyncio
import json
from typing import Any, Collection, Dict, List, Optional, Tuple, Union, get_type_hints

try:
    from llama_index.core.base.llms.types import ChatMessage, MessageRole, ToolCallBlock
    from llama_index.core.bridge.pydantic import Field, PrivateAttr
    from llama_index.core.memory import BaseMemoryBlock, Memory
    from llama_index.core.tools import FunctionTool
    from llama_index.core.tools.utils import create_schema_from_function
except ImportError as e:  # the framework is an optional extra
    raise ImportError("memhouse.adapters.llamaindex needs LlamaIndex (Python 3.11 or newer): install `memhouse[llamaindex]`") from e

from .._generated import IngestResult, MemoryKind
from ..client import MemHouse
from ..hooks import MemoryHooks
from . import _tools


def memory_tools(client: MemHouse, subject: str, *, wait: bool = False) -> List[FunctionTool]:
    """The memory tools `remember`, `recall`, `revise` and `forget`, bound to `subject`.

    Each is one API call and returns the API's answer as JSON text. `wait` asks the API for the
    write gate's decision in the answer of `remember` and `revise`, so the model sees whether a
    memory was stored or held. A failed call is raised; a LlamaIndex agent gives the model the
    error's text as the tool's output, which for an error answer of the API has its status,
    error code and message (`404 not_found: ...`).
    """

    def remember(content: str, kind: Optional[MemoryKind] = None) -> str:
        return json.dumps(client.remember(_tools.remember_request(subject, content, kind, wait)))

    def recall(query: str, k: Optional[int] = None) -> str:
        return json.dumps(client.recall(_tools.recall_request(subject, query, k)))

    def revise(id: str, content: str) -> str:
        return json.dumps(client.revise(_tools.revise_request(id, content, wait)))

    def forget(id: str) -> str:
        return json.dumps(client.forget(_tools.forget_request(id)))

    tools: List[FunctionTool] = []
    for fn, doc in ((remember, _tools.REMEMBER_DOC), (recall, _tools.RECALL_DOC), (revise, _tools.REVISE_DOC), (forget, _tools.FORGET_DOC)):
        description, arguments = _described(doc)
        # The annotations of this module are text, which the framework's schema does not resolve.
        fn.__annotations__ = get_type_hints(fn)
        # The framework reads argument descriptions only from `name (type): text` lines, so the
        # schema is built here with the shared texts. The functions are synchronous (the client
        # is): the framework runs them in a worker thread for an asynchronous call.
        schema = create_schema_from_function(fn.__name__, fn, param_descriptions=arguments)
        tools.append(FunctionTool.from_defaults(fn=fn, name=fn.__name__, description=description, fn_schema=schema))
    return tools


def _described(doc: str) -> Tuple[str, Dict[str, str]]:
    """A tool's shared text as its description and the descriptions of its arguments."""
    description, _, rest = doc.partition("Args:")
    arguments: Dict[str, str] = {}
    for line in rest.splitlines():
        name, colon, text = line.strip().partition(":")
        if colon:
            arguments[name] = text.strip()
    return description.strip(), arguments


class MemHouseMemoryBlock(BaseMemoryBlock[str]):
    """A memory block over MemHouse, for `Memory.from_defaults(memory_blocks=[...])`.

    - Read (before a model call): one recall for the latest user message; the rendered
      memories are the block's content, which the `Memory` puts into the prompt. Nothing is
      recalled when the latest message is not the user's (after the reply, say).
    - Put (the `Memory` hands over the messages that leave its short-term history): each round
      among them, a user message and the assistant's reply to it, is proposed as memory. Set
      `accept_short_term_memory=False` to recall only.

    `session_id` groups the proposed rounds: give the `Memory`'s own to keep them together.
    `wait`, `source`: as for `MemoryHooks`. `recall_options`: further fields of the recall
    (`k`, `kinds`, `token_budget`, `render_format`, ...). The other fields are those of
    `BaseMemoryBlock`; with the default `priority` of 0 the `Memory` never truncates the block,
    so size it with the recall's `token_budget`. At another priority a `Memory` that is over
    its token limit drops the block whole (the framework's default): a rendered block cut at
    some token would not be what MemHouse returned.

    `hooks` is the `MemoryHooks` behind it; `hooks.last_recall` is the latest recall's whole
    answer.
    """

    name: str = Field(default="memhouse", description="The name/identifier of the memory block.")
    description: Optional[str] = Field(default="Long-term memory about the subject of this conversation, recalled from MemHouse for the latest user message.")

    _hooks: MemoryHooks = PrivateAttr()
    _recall_options: Dict[str, Any] = PrivateAttr(default_factory=dict)

    def __init__(
        self,
        client: MemHouse,
        subject: str,
        session_id: Optional[str] = None,
        *,
        wait: bool = False,
        source: Optional[str] = None,
        recall_options: Optional[Dict[str, Any]] = None,
        **fields: Any,
    ) -> None:
        super().__init__(**fields)
        self._hooks = MemoryHooks(client, subject, session_id, wait=wait, source=source)
        self._recall_options = dict(recall_options or {})

    @property
    def hooks(self) -> MemoryHooks:
        return self._hooks

    async def _aget(self, messages: Optional[List[ChatMessage]] = None, **block_kwargs: Any) -> str:
        # The `Memory` reads its blocks with the history, and the input when it has one, as
        # the messages. A model call is about to answer only when the last one is the user's.
        last = messages[-1] if messages else None
        query = (last.content or "") if last is not None and last.role == MessageRole.USER else ""
        if not query:
            return ""
        return await asyncio.to_thread(self._hooks.before_model_call, query, **self._recall_options)

    async def _aput(self, messages: List[ChatMessage]) -> None:
        user: Optional[str] = None
        for message in messages:
            if message.role == MessageRole.USER:
                user = message.content
            elif user and _is_reply(message):
                await asyncio.to_thread(self._hooks.after_turn, user, message.content or "")
                user = None


class MemHouseMemory(Memory):
    """A LlamaIndex `Memory` with MemHouse behind it: `agent.run(..., memory=memory)`.

    Build it with `MemHouseMemory.from_client(client, subject, session_id=None, ...)`. It is a
    `Memory` whose first block is a `MemHouseMemoryBlock`, so what MemHouse recalls for the
    latest user message is in the prompt of every model call. The chat history stays where
    `Memory` keeps it. On top of that, what is put to it is proposed to MemHouse as it comes:

    - a round, when the assistant's reply to the latest user message is put: `ingest`;
    - a tool's result, when the tool message is put: `remember` (see `tool_results`).

    `set` and `reset` change the chat history only: a history given from outside is not
    proposed, and nothing is deleted from MemHouse (use the client's `forget` for that).

    `hooks` is the `MemoryHooks` behind it; `hooks.last_recall` is the latest recall's whole
    answer and `last_turn` the API's answer to the latest proposed round. `tools` is the
    memory tools, for the agent.
    """

    _hooks: Optional[MemoryHooks] = PrivateAttr(default=None)
    _memory_tools: List[FunctionTool] = PrivateAttr(default_factory=list)
    _tool_results: Union[bool, Collection[str]] = PrivateAttr(default=True)
    _last_turn: Optional[IngestResult] = PrivateAttr(default=None)
    # The user message that has no reply yet, and the tool names of the calls seen, by call id.
    _user: Optional[str] = PrivateAttr(default=None)
    _calls: Dict[str, str] = PrivateAttr(default_factory=dict)

    @classmethod
    def class_name(cls) -> str:
        return "MemHouseMemory"

    @classmethod
    def from_client(
        cls,
        client: MemHouse,
        subject: str,
        session_id: Optional[str] = None,
        *,
        wait: bool = False,
        source: Optional[str] = None,
        recall_options: Optional[Dict[str, Any]] = None,
        tool_results: Union[bool, Collection[str]] = True,
        **memory_options: Any,
    ) -> "MemHouseMemory":
        """The memory of one conversation (`session_id`) about one `subject`.

        - `wait`, `source`: as for `MemoryHooks`; `wait` also applies to the tools.
        - `recall_options`: further fields of the recall made when the memory is read (`k`,
          `kinds`, `token_budget`, `render_format`, ...).
        - `tool_results`: which tools' results are proposed as memory: `True` for every tool
          but the memory tools themselves (their results are already memory), `False` for
          none, or the names of the tools. A result whose call the framework did not record
          with the tool's name goes under the name `tool`.
        - `memory_options`: further arguments of `Memory.from_defaults` (`token_limit`,
          `chat_store`, `insert_method`, more `memory_blocks`, ...).
        """
        # Rounds are proposed when they are put, so not again when they leave the history.
        block = MemHouseMemoryBlock(client, subject, session_id, wait=wait, source=source, recall_options=recall_options, accept_short_term_memory=False)
        blocks = [block, *(memory_options.pop("memory_blocks", None) or [])]
        memory = cls.from_defaults(session_id=block.hooks.session_id, memory_blocks=blocks, **memory_options)
        assert isinstance(memory, cls)
        memory._hooks = block.hooks
        memory._memory_tools = memory_tools(client, subject, wait=wait)
        memory._tool_results = tool_results
        # A history given here goes straight to the store, not through `aset`: it is not
        # proposed, but a question it ends with is the one the next reply answers.
        memory._restore(memory_options.get("chat_history") or [])
        return memory

    @property
    def hooks(self) -> MemoryHooks:
        if self._hooks is None:
            # Not a RuntimeError: the framework's synchronous methods report any of those as nested event loops.
            raise ValueError("this MemHouseMemory has no client: build it with MemHouseMemory.from_client(client, subject, ...)")
        return self._hooks

    @property
    def tools(self) -> List[FunctionTool]:
        return list(self._memory_tools)

    @property
    def last_turn(self) -> Optional[IngestResult]:
        return self._last_turn

    async def aput(self, message: ChatMessage) -> None:
        await super().aput(message)
        await self._propose([message])

    async def aput_messages(self, messages: List[ChatMessage]) -> None:
        await super().aput_messages(messages)
        await self._propose(messages)

    async def aset(self, messages: List[ChatMessage]) -> None:
        await super().aset(messages)
        # A history from outside is not proposed. A question it leaves unanswered is the one
        # the next reply answers.
        self._restore(messages)

    async def areset(self, status: Any = None) -> None:
        await super().areset(status)
        # What is left decides: a reset of the whole history leaves no question waiting, one
        # of archived messages only leaves the conversation as it was.
        self._restore(await self.aget_all())

    def _restore(self, history: List[ChatMessage]) -> None:
        """Take the state of a round under way from a history that was not put message by
        message: the user message that has no reply yet, and the names of the tools called
        since. Nothing of the history is proposed."""
        self._user, self._calls = None, {}
        for message in reversed(history):
            if message.role == MessageRole.USER:
                self._user = message.content
                return
            if _is_reply(message):
                return
            # A tool's result, or the assistant's call of one: the question is further back.
            for block in getattr(message, "blocks", []):
                if isinstance(block, ToolCallBlock) and block.tool_call_id:
                    self._calls.setdefault(block.tool_call_id, block.tool_name)
        self._calls = {}

    async def _propose(self, messages: List[ChatMessage]) -> None:
        hooks = self.hooks
        for message in messages:
            if message.role == MessageRole.USER:
                self._user = message.content
            elif message.role == MessageRole.TOOL:
                name = self._calls.get(str(message.additional_kwargs.get("tool_call_id")), "tool")
                if self._wants_result_of(name):
                    await asyncio.to_thread(hooks.on_tool_result, name, message.content or "")
            elif message.role == MessageRole.ASSISTANT:
                for block in message.blocks:
                    if isinstance(block, ToolCallBlock) and block.tool_call_id:
                        self._calls[block.tool_call_id] = block.tool_name
                # Without a user message there is no round to propose.
                if self._user and _is_reply(message):
                    self._last_turn = await asyncio.to_thread(hooks.after_turn, self._user, message.content or "")
                    self._user = None

    def _wants_result_of(self, tool_name: str) -> bool:
        if isinstance(self._tool_results, bool):
            return self._tool_results and tool_name not in _tools.TOOL_NAMES
        return tool_name in self._tool_results


def _is_reply(message: ChatMessage) -> bool:
    """Whether an assistant message is the reply to the user: it has text and calls no tool."""
    if message.role != MessageRole.ASSISTANT or not message.content:
        return False
    return not message.additional_kwargs.get("tool_calls") and not any(isinstance(block, ToolCallBlock) for block in message.blocks)


__all__ = ["MemHouseMemory", "MemHouseMemoryBlock", "memory_tools"]
