#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""An agent with MemHouse memory on Pydantic AI: two conversations about one customer.

In the first the agent is told something and stores it with the `remember` tool. The second is
a new conversation: what MemHouse recalls for the question is added to the agent's instructions
before the model is called, so the agent can answer from memory.

    cd sdk/python
    uv run --python 3.12 --extra pydantic-ai python examples/pydantic_ai_example.py

It needs a MemHouse server: MEMHOUSE_URL (default http://127.0.0.1:7077) and MEMHOUSE_API_KEY.
The model is a stand-in function, so no model provider is called. To use a real model, name it
in EXAMPLE_MODEL the way Pydantic AI names models (`<provider>:<model>`) and add that provider's
extra of `pydantic-ai-slim`, which reads its key from the provider's own environment variable:

    EXAMPLE_MODEL=openai:<model name> uv run --python 3.12 --extra pydantic-ai --with "pydantic-ai-slim[openai]" python examples/pydantic_ai_example.py
"""

import asyncio
import os
import uuid
from typing import Any, List, Optional

from pydantic_ai import Agent
from pydantic_ai.messages import ModelMessage, ModelResponse, TextPart, ToolCallPart, ToolReturnPart, UserPromptPart
from pydantic_ai.models.function import AgentInfo, FunctionModel

from memhouse import MemHouse
from memhouse.adapters.pydantic_ai import MemHouseMemory

INSTRUCTIONS = "You are a support agent. Store what the customer tells you that is worth keeping with the remember tool. Answer questions from what you know about the customer."
CONVERSATIONS = ["Our contract renews on 2027-03-01.", "When does our contract renew?"]


# ---- The model: the only part that differs between the stand-in and a real one. ----


def model(conversation: int) -> Any:
    """The model of the agent: the one EXAMPLE_MODEL names, or the stand-in."""
    return os.environ.get("EXAMPLE_MODEL") or stand_in_model(conversation)


def stand_in_model(conversation: int) -> FunctionModel:
    """Not a model: no provider, no key. It does what a model would be expected to."""

    def store_what_was_said(messages: List[ModelMessage], info: AgentInfo) -> ModelResponse:
        last = messages[-1].parts[-1]
        if isinstance(last, ToolReturnPart):
            return ModelResponse(parts=[TextPart("Thanks, I have noted that.")])
        assert isinstance(last, UserPromptPart)
        return ModelResponse(parts=[ToolCallPart("remember", {"content": last.content}, tool_call_id="call-1")])

    def answer_from_instructions(messages: List[ModelMessage], info: AgentInfo) -> ModelResponse:
        # The memories are the part of the instructions that the adapter added.
        known = (info.instructions or "").replace(INSTRUCTIONS, "").strip()
        return ModelResponse(parts=[TextPart(f"From memory: {known}" if known else "I don't know that yet.")])

    return FunctionModel(store_what_was_said if conversation == 0 else answer_from_instructions)


# ---- The agent: the same code for either model. ----


async def converse(client: MemHouse, subject: str, conversation: int, message: str) -> str:
    # One MemHouseMemory per conversation: `wait` so that the next one sees what this one stored.
    memory = MemHouseMemory(client, subject, session_id=f"conversation-{conversation}", wait=True)
    agent = Agent(model(conversation), instructions=INSTRUCTIONS, capabilities=[memory])
    result = await agent.run(message)
    await memory.end_session()
    return str(result.output)


async def run(client: MemHouse, subject: str) -> List[str]:
    answers = []
    for conversation, message in enumerate(CONVERSATIONS):
        answer = await converse(client, subject, conversation, message)
        print(f"user:  {message}\nagent: {answer}\n")
        answers.append(answer)
    return answers


def main(client: Optional[MemHouse] = None) -> List[str]:
    client = client or MemHouse()
    subject = f"example:pydantic-ai:{uuid.uuid4().hex[:12]}"
    try:
        return asyncio.run(run(client, subject))
    finally:
        client.forget({"subject": subject})  # the example leaves nothing behind


if __name__ == "__main__":
    main()
