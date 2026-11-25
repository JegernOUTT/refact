import pytest
from event_bus_test_client import worker_bus
from owned_chat_sessions import chat, owned_engine, TINY_PNG

pytestmark = pytest.mark.asyncio


async def test_invalid_multimodal_content_rejected(chat):
    body, _ = await chat.command("user_message_versioned", expected=400, content=[{"type": "unknown_type", "data": "some data"}])
    assert "Unknown content type" in body["error"]


async def test_missing_type_field_rejected(chat):
    body, _ = await chat.command("user_message_versioned", expected=400, content=[{"text": "hello"}])
    assert "type" in body["error"]


async def test_empty_content_array_accepted(chat):
    await chat.command("user_message_versioned", content=[])
    user = (await chat.next("message_added", lambda e: e["message"]["role"] == "user"))["message"]
    assert user["content"] == ""
    persisted = next(m for m in (await chat.snapshot())["messages"] if m["message_id"] == user["message_id"])
    assert persisted["content"] == ""


async def test_valid_text_content_accepted(chat):
    await chat.command("user_message_versioned", content=[{"type": "text", "text": "Hello world"}])
    message = (await chat.next("message_added", lambda e: e["message"]["role"] == "user"))["message"]
    assert message["content"] == [{"m_type": "text", "m_content": "Hello world"}]


async def test_too_many_images_rejected(chat):
    body, _ = await chat.command("user_message_versioned", expected=400,
                                 content=[{"type": "image_url", "image_url": {"url": TINY_PNG}}] * 51)
    assert "image" in body["error"].lower()


async def test_trajectory_subscribe_receives_events(chat):
    async with worker_bus(chat.session, chat.engine.base_url) as bus:
        await bus.subscribe(("history.list", None))
        await bus.snapshot("history.list")
        await chat.turn("Trigger owned trajectory persistence")
        while True:
            frame = await bus.record()
            event = frame["payload"]
            if frame["type"] == "delta" and event.get("type") == "updated" and event.get("id") == chat.id:
                break
