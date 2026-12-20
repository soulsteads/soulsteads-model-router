#!/usr/bin/env python3
"""Check a disposable same-host managed Chat Completions tool contract.

Only connects to 127.0.0.1, never follows redirects, and never executes a tool.
"""

import argparse
from contextlib import closing
from http.client import HTTPConnection, HTTPException
import json
from pathlib import Path

PROMPT = {
    "role": "user",
    "content": "Call inventory_lookup for shelf A. After the tool result, "
    "reply exactly NOTEBOOKS=<the count>.",
}
TOOL = {
    "type": "function",
    "function": {
        "name": "inventory_lookup",
        "description": "Look up a synthetic notebook count for a shelf.",
        "parameters": {
            "type": "object",
            "properties": {"shelf": {"type": "string", "enum": ["A"]}},
            "required": ["shelf"],
            "additionalProperties": False,
        },
    },
}
FORCED = {
    "tools": [TOOL],
    "tool_choice": {"type": "function", "function": {"name": "inventory_lookup"}},
}


def chat(port, key, alias, messages, **options):
    body = json.dumps(
        {"model": alias, "messages": messages, "stream": False, "max_tokens": 128, **options}
    )
    with closing(HTTPConnection("127.0.0.1", port, timeout=20)) as connection:
        connection.request(
            "POST",
            "/v1/chat/completions",
            body,
            {"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
        )
        response = connection.getresponse()
        raw = response.read(128 * 1024 + 1)
        if len(raw) > 128 * 1024:
            raise ValueError("response exceeded the smoke check's size limit")
        payload = json.loads(raw)
        if not isinstance(payload, dict):
            raise ValueError("expected a JSON response object")
        return response.status, payload


def assistant(status, payload, alias, finish_reasons):
    if status != 200:
        raise ValueError(f"{alias}: expected success, got HTTP {status}")
    if payload["model"] != alias:
        raise ValueError("response did not use the requested public alias")
    choices = payload["choices"]
    if len(choices) != 1 or choices[0]["finish_reason"] not in finish_reasons:
        raise ValueError("unexpected completion finish reason or choice count")
    message = choices[0]["message"]
    if message["role"] != "assistant":
        raise ValueError("completion did not contain an assistant message")
    return message


def check(port, key, text_alias, tool_alias):
    plain = [{"role": "user", "content": "Say READY."}]
    message = assistant(*chat(port, key, text_alias, plain), text_alias, {"stop", "length"})
    if message.get("tool_calls") or not (message.get("content") or "").strip():
        raise ValueError("text-only alias did not return a plain reply")

    status, refusal = chat(port, key, text_alias, [PROMPT], **FORCED)
    if status != 400 or refusal.get("error", {}).get("message") != "tools are unsupported for this alias":
        raise ValueError(f"text-only control did not reject tools as expected (HTTP {status})")
    print("Text-only control: plain chat passed; the tool request was refused.")

    first = assistant(*chat(port, key, tool_alias, [PROMPT], **FORCED), tool_alias, {"tool_calls"})
    calls = first.get("tool_calls")
    if not isinstance(calls, list) or len(calls) != 1:
        raise ValueError("expected exactly one synthetic lookup call")
    call = calls[0]
    call_id, kind, function = call["id"], call["type"], call["function"]
    name, arguments = function["name"], function["arguments"]
    if not isinstance(call_id, str) or not 0 < len(call_id.encode()) <= 128:
        raise ValueError("invalid tool call ID")
    if kind != "function" or name != "inventory_lookup" or json.loads(arguments) != {"shelf": "A"}:
        raise ValueError("unexpected synthetic function call")

    # Reuse the actual ID and exact arguments string, not provider-only fields.
    # The result is a canned fixture; this program never executes the function.
    history = [
        PROMPT,
        {
            "role": "assistant",
            "content": first.get("content"),
            "tool_calls": [
                {"id": call_id, "type": kind, "function": {"name": name, "arguments": arguments}}
            ],
        },
        {"role": "tool", "tool_call_id": call_id, "content": '{"notebooks":2}'},
    ]
    status, payload = chat(port, key, tool_alias, history, tools=[TOOL], tool_choice="none")
    final = assistant(status, payload, tool_alias, {"stop"})
    if final.get("tool_calls") or (final.get("content") or "").strip() != "NOTEBOOKS=2":
        raise ValueError("completion did not acknowledge the canned tool result")
    print("Tools-enabled alias: schema, one call, and canned result continuation passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=4011, help="configured Router loopback port")
    parser.add_argument("--key-file", type=Path, required=True, help="disposable non-operator key file")
    parser.add_argument("--text-alias", required=True, help="authorized alias that does not support tools")
    parser.add_argument("--tool-alias", required=True, help="authorized managed alias that supports tools")
    args = parser.parse_args()
    if not 1 <= args.port <= 65535 or not args.text_alias or not args.tool_alias or args.text_alias == args.tool_alias:
        parser.error("use a valid loopback port and two distinct nonempty aliases")
    try:
        with args.key_file.open(encoding="ascii") as file:
            raw_key = file.read(4097)
        key = raw_key.strip()
        if len(raw_key) > 4096 or not key or any(not 33 <= ord(char) <= 126 for char in key):
            raise ValueError("invalid fixture key file")
        check(args.port, key, args.text_alias, args.tool_alias)
    except (OSError, HTTPException, ValueError, TypeError, KeyError, AttributeError) as error:
        # Do not print upstream response bodies, arguments, or credentials.
        if type(error) is ValueError:
            parser.exit(1, f"Smoke check failed: {error}\n")
        parser.exit(1, "Smoke check failed: loopback connection or response could not be read.\n")


if __name__ == "__main__":
    main()
