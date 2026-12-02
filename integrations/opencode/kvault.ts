// kvault-managed: written by `kvault setup opencode` (kvault __KVAULT_VERSION__).
// `kvault setup opencode` rewrites this file and `kvault setup opencode --uninstall`
// removes it, so local edits do not last.
//
// Gives opencode what kvault's Claude Code hooks give Claude Code: the session brief
// from `kvault brief` in the system instructions of every model call, and a session
// note in the project's notes whenever the session goes idle or compacts. Everything
// is done by the `kvault` binary; this file only passes opencode's events to it.
//
// One default export serves both lines of opencode: V2 calls `setup()` and V1 (from
// 1.18.29) calls `server()`. Their APIs differ, so each half uses its own.

import { spawn } from "node:child_process";
import type { Hooks, PluginInput } from "@opencode-ai/plugin";
import type { Plugin } from "@opencode/plugin";

const VERSION = "__KVAULT_VERSION__";
/** `KVAULT_BIN` points at a binary off `PATH`. */
const BIN = process.env.KVAULT_BIN || "kvault";
/** Messages sent to `kvault hook stop`: the first prompt plus the latest. */
const MAX_MESSAGES = 400;
/** Characters kept of a message's text, and of a patch. */
const MAX_TEXT = 8_000;
/** Tool arguments kvault reads; the rest (file contents, edits) stay behind. */
const TOOL_KEYS = ["path", "filePath", "file_path", "command", "patchText"];

/**
 * A message in the neutral form `kvault hook --harness opencode` reads. `at` is
 * when a user message was sent or an assistant message finished; a tool call's
 * `at` is when it ran. Both follow the brief, so its notes count as used.
 */
type Message = {
	role: "user" | "assistant";
	at?: string;
	text: string;
	tools: { name: string; input: Record<string, unknown>; at?: string }[];
};

/** Run `kvault` with `input` as JSON on stdin; its stdout, or nothing on failure. */
function kvault(args: string[], input: object, timeoutMs: number): Promise<string | undefined> {
	return new Promise((resolve) => {
		let child;
		try {
			child = spawn(BIN, ["hook", ...args, "--harness", "opencode"], { stdio: ["pipe", "pipe", "ignore"] });
		} catch {
			return resolve(undefined);
		}
		let out = "";
		const timer = setTimeout(() => child.kill(), timeoutMs);
		child.stdout.setEncoding("utf8");
		child.stdout.on("data", (d: string) => (out += d));
		child.on("error", () => {
			clearTimeout(timer);
			resolve(undefined);
		});
		child.on("close", (code) => {
			clearTimeout(timer);
			resolve(code === 0 ? out : undefined);
		});
		child.stdin.on("error", () => {});
		child.stdin.end(JSON.stringify(input));
	});
}

/**
 * State shared by both halves: one brief per session, fetched on first use and
 * reused for every later model call so the system prompt stays the same.
 */
function sessions(log: (msg: string) => void) {
	const briefs = new Map<string, Promise<string | undefined>>();
	/** The last capture started per session; each waits for the one before. */
	const captures = new Map<string, Promise<void>>();

	async function fetchBrief(sessionID: string, cwd: string, resumed: boolean) {
		const out = await kvault(
			["session-start"],
			{ session_id: sessionID, cwd, source: resumed ? "reload" : "startup", adapter_version: VERSION },
			5_000,
		);
		if (!out) return undefined;
		try {
			const parsed = JSON.parse(out) as { context?: string; notices?: string[] };
			for (const n of parsed.notices ?? []) log(n);
			return parsed.context?.trim() || undefined;
		} catch {
			return undefined;
		}
	}

	return {
		/** The brief for a session; `resumed` says it already had history here. */
		brief(sessionID: string, cwd: string, resumed: () => Promise<boolean>) {
			let p = briefs.get(sessionID);
			if (!p) {
				p = resumed().then((r) => fetchBrief(sessionID, cwd, r), () => fetchBrief(sessionID, cwd, false));
				briefs.set(sessionID, p);
			}
			return p;
		},
		capture(event: "stop" | "pre-compact", sessionID: string, cwd: string, messages: () => Promise<Message[]>) {
			const prev = captures.get(sessionID) ?? Promise.resolve();
			const next = prev.then(async () => {
				let all: Message[];
				try {
					all = await messages();
				} catch {
					return;
				}
				const { kept, partial } = trim(all);
				if (kept.length === 0) return;
				await kvault(
					[event],
					{ session_id: sessionID, cwd, messages: kept, partial, adapter_version: VERSION },
					10_000,
				);
			});
			captures.set(sessionID, next);
			return next;
		},
	};
}

/** The first prompt and the latest messages, with long text cut. */
function trim(all: Message[]): { kept: Message[]; partial: boolean } {
	const cut = (m: Message): Message => ({
		...m,
		text: m.text.slice(0, MAX_TEXT),
		tools: m.tools.map((t) => ({ name: t.name, input: pick(t.input), at: t.at })),
	});
	if (all.length <= MAX_MESSAGES) return { kept: all.map(cut), partial: false };
	const first = all.findIndex((m) => m.role === "user");
	const tail = all.slice(-(MAX_MESSAGES - 1));
	const head = first >= 0 && first < all.length - tail.length ? [all[first]] : [];
	return { kept: [...head, ...tail].map(cut), partial: true };
}

function pick(input: unknown): Record<string, unknown> {
	const out: Record<string, unknown> = {};
	if (!input || typeof input !== "object") return out;
	for (const k of TOOL_KEYS) {
		const v = (input as Record<string, unknown>)[k];
		if (typeof v === "string") out[k] = v.slice(0, MAX_TEXT);
	}
	return out;
}

function iso(ms: number | undefined): string | undefined {
	return typeof ms === "number" ? new Date(ms).toISOString() : undefined;
}

// ---- V2 ---------------------------------------------------------------------

type V2Context = Plugin.Context;
type V2Messages = Awaited<ReturnType<V2Context["session"]["context"]>>;

function v2Messages(list: V2Messages): Message[] {
	const out: Message[] = [];
	for (const m of list) {
		if (m.type === "user") {
			out.push({ role: "user", at: iso(m.time.created), text: m.text, tools: [] });
		} else if (m.type === "assistant") {
			const text = m.content.flatMap((c) => (c.type === "text" ? [c.text] : [])).join("\n");
			const tools = m.content.flatMap((c) =>
				c.type === "tool" && typeof c.state.input === "object" && c.state.input !== null
					? [{ name: c.name, input: c.state.input as Record<string, unknown>, at: iso(c.time.ran ?? c.time.created) }]
					: [],
			);
			const at = iso(m.time.completed ?? m.time.created);
			out.push({ role: "assistant", at, text, tools });
		}
	}
	return out;
}

async function setup(ctx: V2Context) {
	const state = sessions((msg) => console.warn(msg));
	/** Sessions with a parent are subagents: no brief, no note. */
	const children = new Map<string, Promise<boolean>>();
	const info = (sessionID: string) => ctx.session.get({ sessionID });
	const isChild = (sessionID: string) => {
		let p = children.get(sessionID);
		if (!p) {
			p = info(sessionID).then((s) => Boolean(s.parentID), () => false);
			children.set(sessionID, p);
		}
		return p;
	};
	const cwd = async (sessionID: string) => {
		try {
			return (await info(sessionID)).location.directory;
		} catch {
			return ctx.location.directory;
		}
	};

	await ctx.session.hook("context", async (event) => {
		const id = event.sessionID;
		if (await isChild(id)) return;
		const brief = await state.brief(id, await cwd(id), async () => {
			const history = await ctx.session.context({ sessionID: id });
			return history.filter((m) => m.type === "user").length > 1;
		});
		if (brief) event.system.push({ type: "text", text: brief });
	});

	const controller = new AbortController();
	void (async () => {
		const events = ctx.event.subscribe({
			types: ["session.execution.succeeded", "session.compaction.started"],
			signal: controller.signal,
		});
		for await (const e of events) {
			const id = e.data.sessionID;
			if (await isChild(id)) continue;
			const kind = e.type === "session.compaction.started" ? "pre-compact" : "stop";
			void state.capture(kind, id, await cwd(id), async () =>
				v2Messages(await ctx.session.context({ sessionID: id })),
			);
		}
	})().catch(() => {});
	return () => controller.abort();
}

// ---- V1 ---------------------------------------------------------------------

type V1Client = PluginInput["client"];
type V1Messages = NonNullable<Awaited<ReturnType<V1Client["session"]["messages"]>>["data"]>;

function v1Messages(list: V1Messages): Message[] {
	const out: Message[] = [];
	for (const { info, parts } of list) {
		const text = parts
			.flatMap((p) => (p.type === "text" && !p.synthetic ? [p.text] : []))
			.join("\n");
		const tools = parts.flatMap((p) =>
			p.type === "tool" && "input" in p.state
				? [{ name: p.tool, input: p.state.input, at: iso("time" in p.state ? p.state.time.start : undefined) }]
				: [],
		);
		const done = info.role === "assistant" ? info.time.completed : undefined;
		out.push({ role: info.role, at: iso(done ?? info.time.created), text, tools });
	}
	return out;
}

async function server(input: PluginInput): Promise<Hooks> {
	const { client } = input;
	const state = sessions((message) => {
		void client.tui.showToast({ body: { message, variant: "info" } }).catch(() => {});
	});
	const sessionInfo = new Map<string, Promise<{ child: boolean; cwd: string }>>();
	const info = (id: string) => {
		let p = sessionInfo.get(id);
		if (!p) {
			p = client.session.get({ path: { id } }).then(
				(r) => ({ child: Boolean(r.data?.parentID), cwd: r.data?.directory || input.directory }),
				() => ({ child: false, cwd: input.directory }),
			);
			sessionInfo.set(id, p);
		}
		return p;
	};
	const messages = async (id: string) => v1Messages((await client.session.messages({ path: { id } })).data ?? []);
	const capture = async (kind: "stop" | "pre-compact", id: string) => {
		const s = await info(id);
		if (!s.child) await state.capture(kind, id, s.cwd, () => messages(id));
	};

	return {
		"experimental.chat.system.transform": async ({ sessionID }, output) => {
			if (!sessionID) return;
			const s = await info(sessionID);
			if (s.child) return;
			const brief = await state.brief(sessionID, s.cwd, async () => {
				const history = await messages(sessionID);
				return history.filter((m) => m.role === "user").length > 1;
			});
			if (brief) output.system.push(brief);
		},
		// V2 sets this itself; V1 needs it for the query log to tie a search to its session.
		"shell.env": async ({ sessionID }, output) => {
			if (sessionID) output.env.OPENCODE_SESSION_ID = sessionID;
		},
		"experimental.session.compacting": async ({ sessionID }) => {
			void capture("pre-compact", sessionID);
		},
		event: async ({ event }) => {
			if (event.type === "session.idle") void capture("stop", event.properties.sessionID);
		},
	};
}

export default { id: "kvault", setup, server } satisfies Plugin.Plugin & { server: typeof server };
