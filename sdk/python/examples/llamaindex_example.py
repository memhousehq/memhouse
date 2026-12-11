#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""An agent with MemHouse memory on LlamaIndex: two conversations about one customer.

In the first the agent is told something and stores it with the `remember` tool. The second is
a new conversation with a new memory object: what MemHouse recalls for the question is put into
the prompt by the memory before the model is called, so the agent can answer from memory.

    cd sdk/python
    uv run --python 3.12 --extra llamaindex python examples/llamaindex_example.py

It needs a MemHouse server: MEMHOUSE_URL (default http://127.0.0.1:7077) and MEMHOUSE_API_KEY.
The model is a stand-in that follows a script, so no model provider is called. To use a real
model, name it in EXAMPLE_MODEL and add the package `llama-index-llms-openai`, which reads its
key from OPENAI_API_KEY:

    EXAMPLE_MODEL=<model name> uv run --python 3.12 --extra llamaindex --with llama-index-llms-openai python examples/llamaindex_example.py
"""

import asyncio
import os
import uuid
from typing import Any, List, Optional, Sequence

from llama_index.core.agent.workflow import FunctionAgent
from llama_index.core.base.llms.types import ChatMessage, MessageRole, ToolCallBlock
from llama_index.core.llms.mock import MockFunctionCallingLLM

from memhouse import MemHouse
from memhouse.adapters.llamaindex import MemHouseMemory

INSTRUCTIONS = "You are a support agent. Store what the customer tells you that is worth keeping with the remember tool. Answer questions from what you know about the customer."
CONVERSATIONS = ["Our contract renews on 2027-03-01.", "When does our contract renew?"]


# ---- The model: the only part that differs between the stand-in and a real one. ----


def model(conversation: int) -> Any:
    """The model of the agent: the one EXAMPLE_MODEL names, or the stand-in."""
    name = os.environ.get("EXAMPLE_MODEL")
    if not name:
        return stand_in_model(conversation)
    from llama_index.llms.openai import OpenAI  # type: ignore[import-untyped]

    return OpenAI(model=name)


def stand_in_model(conversation: int) -> MockFunctionCallingLLM:
    """A scripted model: no provider, no key. It does what a model would be expected to."""

    def store_what_was_said(messages: Sequence[ChatMessage], **options: Any) -> ChatMessage:
        last = messages[-1]
        if last.role == MessageRole.TOOL:
            return ChatMessage(role=MessageRole.ASSISTANT, content="Thanks, I have noted that.")
        return ChatMessage(role=MessageRole.ASSISTANT, blocks=[ToolCallBlock(tool_call_id="call-1", tool_name="remember", tool_kwargs={"content": last.content})])

    def answer_from_memory(messages: Sequence[ChatMessage], **options: Any) -> ChatMessage:
        # The memories are the system message that the adapter's memory added.
        known = "".join(m.content or "" for m in messages if m.role == MessageRole.SYSTEM and "<memory>" in (m.content or ""))
        for tag in ("<memory>", "</memory>", "<memhouse>", "</memhouse>"):
            known = known.replace(tag, "")
        known = known.strip()
        return ChatMessage(role=MessageRole.ASSISTANT, content=f"From memory: {known}" if known else "I don't know that yet.")

    return MockFunctionCallingLLM(response_generator=store_what_was_said if conversation == 0 else answer_from_memory)


# ---- The agent: the same code for either model. ----


async def converse(client: MemHouse, subject: str, conversation: int, message: str) -> str:
    # One MemHouseMemory per conversation: `wait` so that the next one sees what this one stored.
    memory = MemHouseMemory.from_client(client, subject, session_id=f"conversation-{conversation}", wait=True)
    agent = FunctionAgent(llm=model(conversation), system_prompt=INSTRUCTIONS, tools=list(memory.tools))
    response = await agent.run(user_msg=message, memory=memory)
    return str(response)


async def run(client: MemHouse, subject: str) -> List[str]:
    answers = []
    for conversation, message in enumerate(CONVERSATIONS):
        answer = await converse(client, subject, conversation, message)
        print(f"user:  {message}\nagent: {answer}\n")
        answers.append(answer)
    return answers


def main(client: Optional[MemHouse] = None) -> List[str]:
    client = client or MemHouse()
    subject = f"example:llamaindex:{uuid.uuid4().hex[:12]}"
    try:
        return asyncio.run(run(client, subject))
    finally:
        client.forget({"subject": subject})  # the example leaves nothing behind


if __name__ == "__main__":
    main()
