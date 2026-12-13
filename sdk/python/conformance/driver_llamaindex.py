#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""The LlamaIndex adapter as a way into a deployment, for the profile conformance suite.

Speaks the protocol of `driver.py`. Each operation is carried out through the adapter
(`memhouse.adapters.llamaindex`) the way the framework invokes it, with no model in the loop:

- `remember`, `recall`, `revise`, `forget`: the function tool's `acall` with the arguments, as
  an agent calls it for a model's tool call. The tool's output, JSON text, is the API's answer.
- `ingest`: the adapter's memory is put the user message and then the reply, as an agent does
  at the start and at the end of a run: the adapter's after-turn path. The API's answer is the
  adapter's `last_turn`.

The deployment is the one at MEMHOUSE_URL with MEMHOUSE_API_KEY. Needs `memhouse[llamaindex]`.
"""

import asyncio
import json
import sys
from typing import Any, Dict, Optional

from llama_index.core.base.llms.types import ChatMessage, MessageRole

from _serve import is_cleanup, one_round, serve, tool_arguments
from memhouse import MemHouse
from memhouse.adapters.llamaindex import MemHouseMemory, memory_tools


class Driver:
    def __init__(self, client: MemHouse) -> None:
        self.client = client
        # `revise` and `forget` name a record, not a subject: they go to the tools of the
        # subject the scenario is running on.
        self.subject: Optional[str] = None

    def call(self, op: str, body: Dict[str, Any]) -> Any:
        if is_cleanup(op, body):
            return self.client.forget(body)  # type: ignore[arg-type]
        self.subject = body.get("subject") or self.subject
        if not self.subject:
            raise ValueError(f"{op} before any request named a subject")
        return asyncio.run(self.ingest(body) if op == "ingest" else self.tool_call(op, body))

    async def tool_call(self, op: str, body: Dict[str, Any]) -> Any:
        assert self.subject is not None
        tool = next(t for t in memory_tools(self.client, self.subject, wait=bool(body.get("wait"))) if t.metadata.name == op)
        arguments = tool_arguments(body, list(tool.metadata.get_parameters_dict()["properties"]))
        # An error of the API is raised by the tool, and fails the step.
        output = await tool.acall(**arguments)
        return json.loads(output.content)

    async def ingest(self, body: Dict[str, Any]) -> Any:
        assert self.subject is not None
        user, reply = one_round(body)
        memory = MemHouseMemory.from_client(self.client, self.subject, body.get("session_id"), wait=bool(body.get("wait")))
        await memory.aput(ChatMessage(role=MessageRole.USER, content=user))
        await memory.aput_messages([ChatMessage(role=MessageRole.ASSISTANT, content=reply)])
        return memory.last_turn


def main() -> int:
    client = MemHouse()
    try:
        return serve(Driver(client).call)
    finally:
        client.close()


if __name__ == "__main__":
    sys.exit(main())
