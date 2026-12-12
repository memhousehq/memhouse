#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""The Pydantic AI adapter as a way into a deployment, for the profile conformance suite.

Speaks the protocol of `driver.py`. Each operation is carried out through the adapter
(`memhouse.adapters.pydantic_ai`) the way the framework invokes it, with no model in the loop:

- `remember`, `recall`, `revise`, `forget`: the toolset's `call_tool` with a run context and
  the arguments validated by the tool's own validator, as the agent calls it for a model's tool
  call. What the tool returns is the API's answer.
- `ingest`: the capability's `after_run` hook with the user message as the run's prompt and the
  reply as the run's output: the adapter's after-turn path. The API's answer is the adapter's
  `last_turn`.

The deployment is the one at MEMHOUSE_URL with MEMHOUSE_API_KEY. Needs `memhouse[pydantic-ai]`.
"""

import asyncio
import sys
from dataclasses import replace
from typing import Any, Dict, Optional

from pydantic_ai import AgentRunResult, RunContext, RunUsage
from pydantic_ai.models.test import TestModel

from _serve import is_cleanup, one_round, serve, tool_arguments
from memhouse import MemHouse
from memhouse.adapters.pydantic_ai import MemHouseMemory


class Driver:
    def __init__(self, client: MemHouse) -> None:
        self.client = client
        # `revise` and `forget` name a record, not a subject: they go to the tools of the
        # subject the scenario is running on.
        self.subject: Optional[str] = None
        self.calls = 0

    def call(self, op: str, body: Dict[str, Any]) -> Any:
        if is_cleanup(op, body):
            return self.client.forget(body)  # type: ignore[arg-type]
        self.subject = body.get("subject") or self.subject
        if not self.subject:
            raise ValueError(f"{op} before any request named a subject")
        memory = MemHouseMemory(self.client, self.subject, body.get("session_id"), wait=bool(body.get("wait")))
        return asyncio.run(self.ingest(memory, body) if op == "ingest" else self.tool_call(memory, op, body))

    def context(self, prompt: Optional[str] = None) -> RunContext[Any]:
        # A run context needs a model; this one is never called.
        return RunContext(deps=None, model=TestModel(), usage=RunUsage(), prompt=prompt)

    async def tool_call(self, memory: MemHouseMemory, op: str, body: Dict[str, Any]) -> Any:
        context = self.context()
        tool = (await memory.toolset.get_tools(context))[op]
        arguments = tool_arguments(body, list(tool.tool_def.parameters_json_schema["properties"]))
        self.calls += 1
        # An error answer of the API arrives as the adapter's `ModelRetry`, and fails the step.
        return await memory.toolset.call_tool(op, tool.args_validator.validate_python(arguments), replace(context, tool_name=op, tool_call_id=f"call-{self.calls}"), tool)

    async def ingest(self, memory: MemHouseMemory, body: Dict[str, Any]) -> Any:
        user, reply = one_round(body)
        await memory.after_run(self.context(user), result=AgentRunResult(output=reply))
        return memory.last_turn


def main() -> int:
    client = MemHouse()
    try:
        return serve(Driver(client).call)
    finally:
        client.close()


if __name__ == "__main__":
    sys.exit(main())
