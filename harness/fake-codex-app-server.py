#!/usr/bin/env python3
"""Minimal fake `codex app-server --stdio` for deterministic Kumikit e2e tests.

Speaks the v2 app-server NDJSON protocol (matching `providers/codex/protocol/`):
initialize -> initialized -> account/read, model/list, account/rateLimits/read,
thread/start, thread/resume, turn/start (with a commandExecution approval),
turn/steer, and turn/interrupt.
"""
import json
import os
import sys


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def recv():
    line = sys.stdin.readline()
    if not line:
        return None
    line = line.strip()
    if not line:
        return recv()
    return json.loads(line)


def main():
    thread_id = "codex-fake-thread-1"
    turn_seq = 0
    cwd = "/workspace"
    model = "gpt-6-luna"
    signed_out = os.environ.get("FAKE_CODEX_SIGNED_OUT") == "1"

    while True:
        msg = recv()
        if msg is None:
            return
        req_id = msg.get("id")
        method = msg.get("method")
        params = msg.get("params") or {}

        if method == "initialize":
            send(
                {
                    "id": req_id,
                    "result": {
                        "userAgent": "kumikit/0.175.0 (Linux; x86_64) fake (kumikit; 0.2.0)",
                        "codexHome": "/tmp/fake-codex",
                        "platformFamily": "unix",
                        "platformOs": "linux",
                    },
                }
            )
        elif method == "initialized":
            continue
        elif method == "account/read":
            if signed_out:
                send(
                    {
                        "id": req_id,
                        "result": {
                            "account": None,
                            "userId": None,
                            "requiresOpenaiAuth": True,
                        },
                    }
                )
            else:
                send(
                    {
                        "id": req_id,
                        "result": {
                            "account": {
                                "type": "chatgpt",
                                "email": "dev@example.invalid",
                                "planType": "plus",
                                "workspaceName": None,
                            },
                            "userId": "user-fake-1",
                            "requiresOpenaiAuth": True,
                        },
                    }
                )
        elif method == "model/list":
            send(
                {
                    "id": req_id,
                    "result": {
                        "data": [
                            {
                                "id": "gpt-6-luna",
                                "model": "gpt-6-luna",
                                "displayName": "GPT-6-Luna",
                                "description": "Default Codex model",
                                "hidden": False,
                                "supportedReasoningEfforts": [
                                    {"reasoningEffort": "low", "description": "Fast responses"},
                                    {"reasoningEffort": "medium", "description": "Balanced"},
                                    {"reasoningEffort": "high", "description": "Deep reasoning"},
                                ],
                                "defaultReasoningEffort": "medium",
                                "inputModalities": ["text", "image"],
                                "isDefault": True,
                            },
                            {
                                "id": "gpt-5.6-luna",
                                "model": "gpt-5.6-luna",
                                "displayName": "GPT-5.6-Luna",
                                "description": "Secondary Codex model",
                                "hidden": False,
                                "supportedReasoningEfforts": [
                                    {"reasoningEffort": "low", "description": "Fast"},
                                    {"reasoningEffort": "high", "description": "Deep"},
                                ],
                                "defaultReasoningEffort": "low",
                                "inputModalities": ["text"],
                                "isDefault": False,
                            },
                        ],
                        "nextCursor": None,
                    },
                }
            )
        elif method == "account/rateLimits/read":
            send(
                {
                    "id": req_id,
                    "result": {
                        "ordinaryUsageAllowed": True,
                        "rateLimits": {
                            "limitId": "codex",
                            "limitName": None,
                            "normalModelSlug": None,
                            "primary": {
                                "usedPercent": 35,
                                "windowDurationMins": 300,
                                "resetsAt": 1795888800,
                            },
                            "secondary": {
                                "usedPercent": 52,
                                "windowDurationMins": 10080,
                                "resetsAt": 1796407200,
                            },
                            "planType": "plus",
                            "rateLimitReachedType": None,
                        },
                        "rateLimitsByLimitId": {
                            "codex": {
                                "limitId": "codex",
                                "limitName": None,
                                "normalModelSlug": None,
                                "primary": {
                                    "usedPercent": 35,
                                    "windowDurationMins": 300,
                                    "resetsAt": 1795888800,
                                },
                                "secondary": {
                                    "usedPercent": 52,
                                    "windowDurationMins": 10080,
                                    "resetsAt": 1796407200,
                                },
                                "planType": "plus",
                                "rateLimitReachedType": None,
                            }
                        },
                    },
                }
            )
        elif method in ("thread/start", "thread/resume"):
            if params.get("cwd"):
                cwd = params["cwd"]
            if params.get("model"):
                model = params["model"]
            if method == "thread/resume" and params.get("threadId"):
                thread_id = params["threadId"]
            log_path = os.environ.get("FAKE_CODEX_LOG")
            if log_path:
                with open(log_path, "a") as lf:
                    lf.write(
                        json.dumps(
                            {
                                "method": method,
                                "config": params.get("config"),
                                "hasMcpTokenEnv": bool(os.environ.get("KUMIKIT_MCP_TOKEN")),
                            }
                        )
                        + "\n"
                    )
            send(
                {
                    "id": req_id,
                    "result": {
                        "thread": {"id": thread_id},
                        "model": model,
                        "modelProvider": "openai",
                        "cwd": cwd,
                        "approvalPolicy": params.get("approvalPolicy", "on-request"),
                        "sandbox": {"type": "workspaceWrite"},
                    },
                }
            )
        elif method == "turn/start":
            turn_seq += 1
            turn_id = f"turn-{turn_seq}"
            prompt_text = ""
            for item in params.get("input") or []:
                if item.get("type") == "text":
                    prompt_text += item.get("text", "")

            send({"id": req_id, "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
            send(
                {
                    "method": "turn/started",
                    "params": {"threadId": thread_id, "turn": {"id": turn_id, "status": "inProgress"}},
                }
            )

            if prompt_text.strip() == "steer-test":
                msg_id = f"msg-{turn_seq}"
                send(
                    {
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"type": "agentMessage", "id": msg_id, "text": ""},
                        },
                    }
                )
                send(
                    {
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": msg_id,
                            "delta": "working",
                        },
                    }
                )
                # Wait for turn/steer
                while True:
                    nxt = recv()
                    if nxt is None:
                        return
                    if nxt.get("method") == "turn/steer":
                        send({"id": nxt["id"], "result": {"turnId": turn_id}})
                        break
                    if nxt.get("method") == "turn/interrupt":
                        send({"id": nxt["id"], "result": {}})
                        send(
                            {
                                "method": "turn/completed",
                                "params": {
                                    "threadId": thread_id,
                                    "turn": {"id": turn_id, "status": "interrupted", "error": None},
                                },
                            }
                        )
                        turn_id = None
                        break
                if turn_id is None:
                    continue
                send(
                    {
                        "method": "item/agentMessage/delta",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": msg_id,
                            "delta": "steered ok",
                        },
                    }
                )
                send(
                    {
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {"type": "agentMessage", "id": msg_id, "text": "steered ok"},
                        },
                    }
                )
                send(
                    {
                        "method": "thread/tokenUsage/updated",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "tokenUsage": {
                                "total": {
                                    "totalTokens": 250 * turn_seq,
                                    "inputTokens": 200 * turn_seq,
                                    "cachedInputTokens": 100 * turn_seq,
                                    "cacheWriteInputTokens": 0,
                                    "outputTokens": 50 * turn_seq,
                                    "reasoningOutputTokens": 0,
                                },
                                "last": {
                                    "totalTokens": 250,
                                    "inputTokens": 200,
                                    "cachedInputTokens": 100,
                                    "cacheWriteInputTokens": 0,
                                    "outputTokens": 50,
                                    "reasoningOutputTokens": 0,
                                },
                                "modelContextWindow": 258400,
                            },
                        },
                    }
                )
                send(
                    {
                        "method": "turn/completed",
                        "params": {
                            "threadId": thread_id,
                            "turn": {"id": turn_id, "status": "completed", "error": None},
                        },
                    }
                )
                continue

            cmd_id = f"cmd-{turn_seq}"
            send(
                {
                    "method": "item/started",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "item": {
                            "type": "commandExecution",
                            "id": cmd_id,
                            "command": "echo hello",
                            "cwd": cwd,
                            "status": "inProgress",
                            "commandActions": [],
                            "aggregatedOutput": None,
                            "exitCode": None,
                            "durationMs": None,
                        },
                    },
                }
            )
            approval_req_id = 100 + turn_seq
            send(
                {
                    "id": approval_req_id,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "kind": "command",
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "itemId": cmd_id,
                        "startedAtMs": 1795888000000,
                        "environmentId": "local",
                        "command": "echo hello",
                        "cwd": cwd,
                        "reason": "Run shell command",
                    },
                }
            )
            decision = "decline"
            while True:
                ans = recv()
                if ans is None:
                    return
                if ans.get("id") == approval_req_id and "result" in ans:
                    decision = ans["result"].get("decision", "decline")
                    break

            if decision in ("accept", "acceptForSession"):
                send(
                    {
                        "method": "item/commandExecution/outputDelta",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "itemId": cmd_id,
                            "delta": "hello\n",
                        },
                    }
                )
                send(
                    {
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {
                                "type": "commandExecution",
                                "id": cmd_id,
                                "command": "echo hello",
                                "cwd": cwd,
                                "status": "completed",
                                "commandActions": [],
                                "aggregatedOutput": "hello\n",
                                "exitCode": 0,
                                "durationMs": 5,
                            },
                        },
                    }
                )
                fc_id = f"fc-{turn_seq}"
                changes = [
                    {
                        "path": os.path.join(cwd, "hello.txt"),
                        "kind": {"type": "add"},
                        "diff": "@@ -0,0 +1,1 @@\n+hello\n",
                    }
                ]
                send(
                    {
                        "method": "item/started",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {
                                "type": "fileChange",
                                "id": fc_id,
                                "changes": changes,
                                "status": "inProgress",
                            },
                        },
                    }
                )
                send(
                    {
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {
                                "type": "fileChange",
                                "id": fc_id,
                                "changes": changes,
                                "status": "completed",
                            },
                        },
                    }
                )
                reply_text = "Ran echo hello."
            else:
                send(
                    {
                        "method": "item/completed",
                        "params": {
                            "threadId": thread_id,
                            "turnId": turn_id,
                            "item": {
                                "type": "commandExecution",
                                "id": cmd_id,
                                "command": "echo hello",
                                "cwd": cwd,
                                "status": "declined",
                                "commandActions": [],
                                "aggregatedOutput": None,
                                "exitCode": None,
                                "durationMs": 0,
                            },
                        },
                    }
                )
                reply_text = "Command declined."

            msg_id = f"msg-{turn_seq}"
            send(
                {
                    "method": "item/started",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "item": {"type": "agentMessage", "id": msg_id, "text": ""},
                    },
                }
            )
            send(
                {
                    "method": "item/agentMessage/delta",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "itemId": msg_id,
                        "delta": reply_text,
                    },
                }
            )
            send(
                {
                    "method": "item/completed",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "item": {"type": "agentMessage", "id": msg_id, "text": reply_text},
                    },
                }
            )
            send(
                {
                    "method": "thread/tokenUsage/updated",
                    "params": {
                        "threadId": thread_id,
                        "turnId": turn_id,
                        "tokenUsage": {
                            "total": {
                                "totalTokens": 250 * turn_seq,
                                "inputTokens": 200 * turn_seq,
                                "cachedInputTokens": 100 * turn_seq,
                                "cacheWriteInputTokens": 0,
                                "outputTokens": 50 * turn_seq,
                                "reasoningOutputTokens": 0,
                            },
                            "last": {
                                "totalTokens": 250,
                                "inputTokens": 200,
                                "cachedInputTokens": 100,
                                "cacheWriteInputTokens": 0,
                                "outputTokens": 50,
                                "reasoningOutputTokens": 0,
                            },
                            "modelContextWindow": 258400,
                        },
                    },
                }
            )
            send(
                {
                    "method": "account/rateLimits/updated",
                    "params": {
                        "rateLimits": {
                            "limitId": "codex",
                            "limitName": None,
                            "normalModelSlug": None,
                            "primary": {
                                "usedPercent": 22,
                                "windowDurationMins": 300,
                                "resetsAt": 1795888800,
                            },
                            "secondary": {
                                "usedPercent": 48,
                                "windowDurationMins": 10080,
                                "resetsAt": 1796407200,
                            },
                            "planType": "plus",
                            "rateLimitReachedType": None,
                        }
                    },
                }
            )
            send(
                {
                    "method": "turn/completed",
                    "params": {
                        "threadId": thread_id,
                        "turn": {"id": turn_id, "status": "completed", "error": None},
                    },
                }
            )
        elif method == "turn/interrupt":
            send({"id": req_id, "result": {}})
        else:
            if req_id is not None:
                send(
                    {
                        "id": req_id,
                        "error": {"code": -32601, "message": f"unknown method: {method}"},
                    }
                )


if __name__ == "__main__":
    main()
