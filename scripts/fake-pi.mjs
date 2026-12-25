#!/usr/bin/env node

// A scripted fake `pi --mode rpc` for deterministic component tests: no model,
// no network. Reads JSONL commands on stdin, emits canned responses/events.
import { readFileSync } from "node:fs";

let buf = "";
const write = (o) => process.stdout.write(JSON.stringify(o) + "\n");
const reply = (cmd, id, data) =>
	write({ type: "response", command: cmd, success: true, id, data });
const replyError = (cmd, id, error) =>
	write({ type: "response", command: cmd, success: false, id, error });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// pi emits agent_end per low-level run, then agent_settled once the whole
// session-level run is done. Clients must wait for agent_settled.
const settle = () => {
	write({ type: "agent_end", messages: [], willRetry: false });
	write({ type: "agent_settled" });
};
const argValue = (flag) => {
	const index = process.argv.indexOf(flag);
	return index >= 0 ? process.argv[index + 1] : undefined;
};
const failStartup = (message) => {
	console.error(message);
	process.exit(2);
};
const mcpConfigPath = argValue("--mcp-config");
let mcpConfig = null;
if (mcpConfigPath) {
	try {
		mcpConfig = JSON.parse(readFileSync(mcpConfigPath, "utf8"));
	} catch (error) {
		failStartup(`failed to read --mcp-config: ${error.message}`);
	}
}
if (process.env.PI_FAKE_EXPECT_MCP_CONFIG === "1") {
	const servers = mcpConfig?.mcpServers;
	if (
		servers?.["stdio-tools"]?.command !== "/bin/echo" ||
		servers?.["stdio-tools"]?.args?.[0] !== "mcp" ||
		servers?.["stdio-tools"]?.env?.TOKEN !== "secret" ||
		servers?.["http-tools"]?.url !== "http://127.0.0.1:65535/mcp" ||
		servers?.["http-tools"]?.headers?.Authorization !== "Bearer test"
	) {
		failStartup("missing or invalid --mcp-config");
	}
}

const MODELS = [
	{ id: "m1", name: "Model One", provider: "prov" },
	{ id: "m2", name: "Model Two", provider: "prov" },
];
const THINKING_LEVELS = ["off", "minimal", "low", "medium", "high"];
const HISTORY = [
	{ role: "user", content: "prior question" },
	{
		role: "assistant",
		content: [
			{
				type: "toolCall",
				id: "h1",
				name: "read",
				arguments: { path: "a.txt" },
			},
		],
	},
	{
		role: "toolResult",
		toolCallId: "h1",
		toolName: "read",
		content: [{ type: "text", text: "file body" }],
		isError: false,
	},
	{ role: "assistant", content: [{ type: "text", text: "prior answer" }] },
];

let serializedPromptActive = false;
let serializedPromptCount = 0;
const uiWaiters = new Map();

async function runSerializedPrompt() {
	const n = ++serializedPromptCount;
	if (serializedPromptActive) {
		write({
			type: "message_update",
			assistantMessageEvent: { type: "text_delta", delta: "OVERLAP" },
		});
		settle();
		return;
	}
	serializedPromptActive = true;
	await sleep(parseInt(process.env.PI_FAKE_SERIAL_PROMPT_MS || "25", 10));
	write({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: `serialized-${n}` },
	});
	settle();
	serializedPromptActive = false;
}

function waitForUi(id, timeoutMs) {
	return new Promise((resolve) => {
		const timeout = setTimeout(() => {
			if (uiWaiters.delete(id)) resolve(null);
		}, timeoutMs);
		uiWaiters.set(id, (value) => {
			clearTimeout(timeout);
			resolve(value);
		});
	});
}

async function runPermissionPrompt() {
	const id = `perm-${Date.now()}`;
	write({
		type: "extension_ui_request",
		id,
		method: "confirm",
		title: "Allow bash?",
		message: "bash: true",
	});
	const response = await waitForUi(id, 1000);
	write({
		type: "message_update",
		assistantMessageEvent: {
			type: "text_delta",
			delta: response?.confirmed ? "allowed" : "denied",
		},
	});
	settle();
}

async function runPrompt(message = "") {
	const bench = parseInt(process.env.PI_FAKE_BENCH_DELTAS || "0", 10);
	if (bench > 0) {
		// high-throughput mode: emit `bench` tiny text deltas as fast as possible.
		for (let n = 0; n < bench; n++) {
			write({
				type: "message_update",
				assistantMessageEvent: { type: "text_delta", delta: "tok " },
			});
		}
		settle();
		return;
	}
	if (message === "serialize-check") {
		await runSerializedPrompt();
		return;
	}
	if (message === "permission-timeout") {
		await runPermissionPrompt();
		return;
	}
	if (message === "exit-early") {
		process.exit(0);
	}

	await sleep(5);
	// contiguous thinking burst
	write({
		type: "message_update",
		assistantMessageEvent: { type: "thinking_delta", delta: "pon" },
	});
	write({
		type: "message_update",
		assistantMessageEvent: { type: "thinking_delta", delta: "dering" },
	});
	// contiguous text burst -> should coalesce to "Hello"
	write({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: "Hel" },
	});
	write({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: "lo" },
	});
	await sleep(5);
	write({
		type: "tool_execution_start",
		toolCallId: "tc1",
		toolName: "bash",
		args: { command: "echo hi" },
	});
	write({
		type: "tool_execution_end",
		toolCallId: "tc1",
		toolName: "bash",
		result: { content: [{ type: "text", text: "hi" }] },
		isError: false,
	});
	await sleep(5);
	// an edit tool -> should surface as a structured diff
	write({
		type: "tool_execution_start",
		toolCallId: "tc2",
		toolName: "edit",
		args: { path: "/tmp/x.txt", edits: [{ oldText: "foo", newText: "bar" }] },
	});
	write({
		type: "tool_execution_end",
		toolCallId: "tc2",
		toolName: "edit",
		result: {
			content: [{ type: "text", text: "Successfully replaced 1 block(s)" }],
		},
		isError: false,
	});
	await sleep(5);
	// a low-level run ends and pi keeps going (compaction/queued work)
	write({ type: "agent_end", messages: [], willRetry: false });
	write({
		type: "message_update",
		assistantMessageEvent: { type: "text_delta", delta: " world" },
	});
	settle();
}

process.stdin.on("data", (d) => {
	buf += d;
	let i;
	while ((i = buf.indexOf("\n")) >= 0) {
		const line = buf.slice(0, i);
		buf = buf.slice(i + 1);
		if (!line.trim()) continue;
		let m;
		try {
			m = JSON.parse(line);
		} catch {
			continue;
		}
		switch (m.type) {
			case "get_state":
				reply("get_state", m.id, {
					thinkingLevel: "low",
					model: MODELS[0],
					sessionId: "fake",
					sessionFile: "/tmp/fake.jsonl",
					isStreaming: false,
				});
				break;
			case "get_available_models":
				reply("get_available_models", m.id, { models: MODELS });
				break;
			case "get_available_thinking_levels":
				reply("get_available_thinking_levels", m.id, { levels: THINKING_LEVELS });
				break;
			case "get_commands":
				reply("get_commands", m.id, { commands: [] });
				break;
			case "get_messages":
				reply("get_messages", m.id, { messages: HISTORY });
				break;
			case "set_model":
				if (m.modelId === "bad")
					replyError("set_model", m.id, "no API key for that model");
				else
					reply("set_model", m.id, {
						model: { id: m.modelId, provider: m.provider },
					});
				break;
			case "set_thinking_level":
				if (!THINKING_LEVELS.includes(m.level))
					replyError("set_thinking_level", m.id, "model does not support that level");
				else reply("set_thinking_level", m.id, { thinkingLevel: m.level });
				break;
			case "prompt":
				if (m.message === "reject-prompt")
					replyError("prompt", m.id, "no API key for that model");
				else {
					if (m.id) reply("prompt", m.id, {});
					runPrompt(m.message);
				}
				break;
			case "abort":
				settle();
				break;
			case "extension_ui_response": {
				const waiter = uiWaiters.get(m.id);
				if (waiter) {
					uiWaiters.delete(m.id);
					waiter(m);
				}
				break;
			}
			default:
				if (m.id) reply(m.type, m.id, {});
		}
	}
});
